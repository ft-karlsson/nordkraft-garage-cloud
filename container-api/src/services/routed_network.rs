// src/services/routed_network.rs — NETWORK_MODE=routed
//
// The network mode for nodes where layer 2 is not ours: cloud servers, where
// the provider drops frames from addresses it did not hand out and macvlan
// cannot work.
//
// A user still owns 172.21.S.0/24, but only as an address plan. There is no
// device per user and no shared segment. Every sandbox gets a point-to-point
// link to the node (the CNI `ptp` plugin) and one neighbour, the node, to
// which it sends everything, including traffic for the same user's other
// sandboxes. The node gets one /32 route per sandbox and decides every packet
// in its own ruleset (services/worker_ruleset.rs). Whether another sandbox is
// on this node or on another is then only a question of where a route points.

use std::path::{Path, PathBuf};
use tracing::{debug, info};

/// Where nerdctl looks for network definitions. Any conflist here is a
/// network a container can be started on by name.
pub const CNI_CONF_DIR: &str = "/etc/cni/net.d";

/// Link MTU: room for the WireGuard header on the way to and from VPN clients.
pub const LINK_MTU: u32 = 1420;

pub struct RoutedNetwork {
    conf_dir: PathBuf,
}

impl Default for RoutedNetwork {
    fn default() -> Self {
        Self::new(CNI_CONF_DIR)
    }
}

impl RoutedNetwork {
    pub fn new(conf_dir: impl Into<PathBuf>) -> Self {
        Self {
            conf_dir: conf_dir.into(),
        }
    }

    /// Network name for a user slot: nk-user-{slot}
    pub fn network_name_for_slot(&self, user_slot: i32) -> String {
        network_name(user_slot)
    }

    fn conflist_path(&self, user_slot: i32) -> PathBuf {
        self.conf_dir
            .join(format!("{}.conflist", network_name(user_slot)))
    }

    /// Make sure the network definition of a user exists and is current.
    /// Idempotent; the file is replaced atomically when it differs.
    pub async fn ensure_network_for_slot(
        &self,
        user_slot: i32,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if !(1..=254).contains(&user_slot) {
            return Err(format!("user slot {user_slot} has no 172.21.S.0/24 range").into());
        }
        let path = self.conflist_path(user_slot);
        let wanted = conflist(user_slot);
        if tokio::fs::read_to_string(&path).await.ok().as_deref() == Some(wanted.as_str()) {
            debug!("network {} already defined", network_name(user_slot));
            return Ok(());
        }
        write_atomically(&path, &wanted).await?;
        info!(
            "🌐 Routed network {} defined (172.21.{}.0/24, one link per sandbox)",
            network_name(user_slot),
            user_slot
        );
        Ok(())
    }

    /// nerdctl arguments that attach a container with a fixed address.
    pub fn get_network_args_with_ipv4(&self, user_slot: i32, ipv4_address: &str) -> Vec<String> {
        vec![
            "--network".to_string(),
            network_name(user_slot),
            "--ip".to_string(),
            ipv4_address.to_string(),
        ]
    }
}

pub fn network_name(user_slot: i32) -> String {
    format!("nk-user-{user_slot}")
}

/// The CNI definition of one user's network.
///
/// `ptp` gives each container its own veth pair to the node and installs the
/// /32 route on the node side. No masquerade (addresses stay true end to
/// end), no `firewall` plugin (the node's own ruleset is the only filter),
/// and `host-local` only so nerdctl's `--ip` has a range to check against.
pub fn conflist(user_slot: i32) -> String {
    let doc = serde_json::json!({
        "cniVersion": "1.0.0",
        "name": network_name(user_slot),
        "plugins": [{
            "type": "ptp",
            "ipMasq": false,
            "mtu": LINK_MTU,
            "ipam": {
                "type": "host-local",
                "ranges": [[{
                    "subnet": format!("172.21.{user_slot}.0/24"),
                    "gateway": format!("172.21.{user_slot}.1"),
                }]],
                "routes": [{ "dst": "0.0.0.0/0" }],
            },
        }],
    });
    let mut text = serde_json::to_string_pretty(&doc).expect("static JSON");
    text.push('\n');
    text
}

async fn write_atomically(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    let tmp = path.with_extension("conflist.tmp");
    tokio::fs::write(&tmp, content).await?;
    tokio::fs::rename(&tmp, path).await
}

/// A node that routes for its sandboxes must forward. Returns whether it had
/// to be switched on (the installer persists it; this is the safety net).
pub async fn ensure_ip_forward() -> std::io::Result<bool> {
    const KNOB: &str = "/proc/sys/net/ipv4/ip_forward";
    if tokio::fs::read_to_string(KNOB).await?.trim() == "1" {
        return Ok(false);
    }
    tokio::fs::write(KNOB, "1\n").await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflist_is_a_ptp_link_without_masquerade_or_firewall() {
        let doc: serde_json::Value = serde_json::from_str(&conflist(7)).unwrap();
        assert_eq!(doc["name"], "nk-user-7");
        let plugins = doc["plugins"].as_array().unwrap();
        assert_eq!(plugins.len(), 1, "no firewall or portmap plugin");
        assert_eq!(plugins[0]["type"], "ptp");
        assert_eq!(plugins[0]["ipMasq"], false);
        assert_eq!(plugins[0]["mtu"], 1420);
        assert_eq!(
            plugins[0]["ipam"]["ranges"][0][0]["subnet"],
            "172.21.7.0/24"
        );
        assert_eq!(plugins[0]["ipam"]["routes"][0]["dst"], "0.0.0.0/0");
    }

    #[test]
    fn network_args_carry_the_allocated_address() {
        let net = RoutedNetwork::default();
        assert_eq!(
            net.get_network_args_with_ipv4(3, "172.21.3.12"),
            ["--network", "nk-user-3", "--ip", "172.21.3.12"]
        );
    }

    #[tokio::test]
    async fn ensure_writes_once_and_rewrites_a_stale_file() {
        let dir = std::env::temp_dir().join(format!("nk-routed-{}", std::process::id()));
        let net = RoutedNetwork::new(&dir);
        net.ensure_network_for_slot(2).await.unwrap();
        let path = dir.join("nk-user-2.conflist");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), conflist(2));

        std::fs::write(&path, "{}").unwrap();
        net.ensure_network_for_slot(2).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), conflist(2));
        assert!(!dir.join("nk-user-2.conflist.tmp").exists());

        assert!(net.ensure_network_for_slot(0).await.is_err());
        assert!(net.ensure_network_for_slot(255).await.is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
