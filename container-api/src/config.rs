// config.rs - Complete configuration with nerdctl/Kata runtime support
use serde::Deserialize;
use std::env;

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    // Core settings
    pub dev_mode: bool,
    pub dev_user_public_key: String,
    pub database_url: String,

    // Node operation configuration
    pub mode: OperationMode,
    pub node_id: String,
    pub bind_address: String,
    pub bind_port: u16,
    pub heartbeat_interval_seconds: u64,

    // NATS configuration
    pub nats_url: String,
    pub nats_enabled: bool,
    pub nats_reconnect_attempts: u32,
    pub nats_reconnect_delay_ms: u64,

    // Legacy HTTP configuration (for backward compatibility)
    pub controller_url: Option<String>,
    pub cluster_state_broadcast_interval: u64,

    // Agent networking (for return routes to controller)
    pub controller_internal_ip: String,
    pub agent_interface: String,
    pub vpn_network: String,
    pub container_network: String,
    pub local_network: String,

    // ACME/Let's Encrypt configuration
    pub acme_account_name: String,
    pub acme_http01_webrootfolder: String,

    // Container runtime configuration
    pub container_runtime: String, // "nerdctl" (or "podman" for fallback)
    /// RUNTIME=kata|gvisor|runc: what isolates a container on this node.
    /// An explicit choice; a node that cannot provide it refuses to start.
    pub runtime: Runtime,
    pub kata_runtime_class: String, // "io.containerd.kata.v2"
    /// RUNSC_PATH (default /usr/local/bin/runsc): the gVisor binary.
    pub runsc_path: String,
    pub container_restart_policy: String, // "unless-stopped"

    // Admin API security (for signup-api → container-api provisioning)
    pub admin_api_key: String, // Shared secret for /api/admin/* endpoints
    pub admin_allowed_ips: Vec<String>, // Source IPs allowed to call admin endpoints
    pub wg_interface: String,  // WireGuard interface name (for wg set commands)
    /// What the generated nftables ruleset does with VPN traffic no rule
    /// accepts: "drop" (default, what production runs) or "audit" (policy
    /// accept, log + count only — for a node migrating from the installer's
    /// accept-by-default chain). See setup/CHILD_PEERS.md.
    pub vpn_deny_mode: String,
    /// Keep WireGuard peers the database does not know instead of removing
    /// them (default false: the DB is the single source of truth).
    pub wg_keep_stray_peers: bool,

    // Quota enforcement (cloud.nordkraft.io = true, self-hosted = false)
    pub quota_enforced: bool,
    /// Per-volume disk limits on the node (XFS project quotas): "auto"
    /// (default: enforce where the filesystem allows, warn otherwise),
    /// "required" (refuse persistent deploys that cannot be limited) or
    /// "off". See setup/VOLUME_QUOTAS.md.
    pub volume_quota: crate::services::volume_quota::QuotaMode,
    /// containerd snapshotter for container root filesystems, passed to
    /// `nerdctl --snapshotter`. Unset = containerd's default (overlayfs, no
    /// size limit). Production nodes run "erofs": every container gets a
    /// fixed-size writable layer, sized by `default_size` in containerd's
    /// erofs section. See setup/VOLUME_QUOTAS.md, "Rootfs".
    pub rootfs_snapshotter: Option<String>,
    /// Controller: percent of each node disk that is never handed out when
    /// placing containers (volumes filesystem by allocation, rootfs by free
    /// space). See services/node_capacity.rs.
    pub node_disk_reserve_percent: u64,
    /// Controller: what one container's own filesystem may grow to on a node,
    /// in MB. Must match the nodes' erofs `default_size` (4GiB).
    pub node_rootfs_size_mb: u64,

    // Container networking: "macvlan" (production, containers get LAN IPs)
    // or "bridge" (dev/local, containers behind nerdctl's default bridge with
    // published ports). Bridge needs no physical interface, no shims, no
    // routes — it is what `serve --dev` uses.
    pub network_mode: NetworkMode,
    /// EGRESS_ADDRESS: the installation's egress server. When set, sandboxes
    /// use it as their resolver and it is their only way out (routed mode).
    pub egress_address: Option<String>,
    // Address published ports bind to in bridge mode (default 0.0.0.0)
    pub bridge_publish_addr: String,
    // Hostname/IP to print in access URLs (bridge mode). Default: derived from
    // bridge_publish_addr. Set to e.g. "nordkraft.orb.local" inside OrbStack.
    pub public_host: Option<String>,
    // Seconds to wait for SIGTERM before SIGKILL on stop (default 30)
    pub container_stop_timeout: u32,
    // containerd gRPC socket + namespace, used for exec/shell sessions.
    // nerdctl's default namespace is "default"; the socket is root-owned.
    pub containerd_socket: String,
    pub containerd_namespace: String,
    // Upper bound for one volume restore upload (VOLUME_RESTORE_MAX_BYTES, default 20 GiB).
    pub volume_restore_max_bytes: u64,

    // Account deletion (services/account_deletion.rs). The signup backend sends
    // the customer mail; in production it runs on the same host.
    pub signup_api_url: String, // SIGNUP_API_URL, default http://127.0.0.1:8000
    pub account_deletion_grace_days: i64, // ACCOUNT_DELETION_GRACE_DAYS, default 14
    /// ACCOUNT_DELETION_AUTO_PURGE (default true): the runner purges due
    /// deletions itself. `false` only logs them, for the admin purge to finish.
    pub account_deletion_auto_purge: bool,
    pub account_deletion_interval_seconds: u64, // ACCOUNT_DELETION_INTERVAL, default 600

    // Energy transparency (see setup/ENERGY.md)
    /// ENERGY_ENABLED (default true): agents sample CPU time per container,
    /// the controller attributes meter readings and polls Energinet.
    pub energy_enabled: bool,
    /// ENERGY_SAMPLE_INTERVAL (default 60): seconds between CPU samples.
    pub energy_sample_interval_seconds: u64,
    // Monitoring Foundation (see setup/MONITORING.md)
    /// MONITORING_ENABLED (default true): agents snapshot container states
    /// and publish telemetry; the controller ingests, rolls up, evaluates.
    pub monitoring_enabled: bool,
    /// MONITORING_SAMPLE_INTERVAL (default 60): seconds between telemetry
    /// messages. The state scan is every heartbeat regardless.
    pub monitoring_sample_interval_seconds: u64,
    /// MONITORING_ALERTS (default true): controller pushes alarm transitions
    /// to the owner; false still records them in `alarms`.
    pub monitoring_alerts: bool,
    /// ENERGY_PRICE_AREA (default DK1): Energinet price area for nodes that
    /// have none set, and for the "grid now" line.
    pub energy_price_area: String,
    /// ENERGINET_API_URL (default https://api.energidataservice.dk).
    pub energinet_api_url: String,
}

/// What isolates a container from the host and from other containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    /// A micro-VM per container (Kata Containers on KVM).
    Kata,
    /// A user-space kernel per container (gVisor). Needs no nested
    /// virtualisation, so it runs on ordinary cloud servers.
    Gvisor,
    /// Plain containers. Development and trusted single-user nodes only.
    Runc,
}

impl Runtime {
    pub fn as_str(&self) -> &'static str {
        match self {
            Runtime::Kata => "kata",
            Runtime::Gvisor => "gvisor",
            Runtime::Runc => "runc",
        }
    }

    /// Resolve the runtime from RUNTIME, or from the variables it replaces.
    ///
    /// `runtime` is the value of RUNTIME; `use_kata` and `disable_kata` are
    /// the old USE_KATA and DISABLE_KATA, read for one release so existing
    /// nodes keep their behaviour. An unknown RUNTIME is an error, never a
    /// default: a typo must not turn isolation off.
    pub fn resolve(
        runtime: Option<&str>,
        use_kata: Option<&str>,
        disable_kata: Option<&str>,
        runs_containers: bool,
    ) -> Result<(Runtime, Option<&'static str>), String> {
        if let Some(value) = runtime.filter(|v| !v.trim().is_empty()) {
            return value.parse().map(|r| (r, None));
        }
        let truthy = |v: Option<&str>| v.map(|s| s.trim().eq_ignore_ascii_case("true"));
        if truthy(disable_kata) == Some(true) {
            return Ok((Runtime::Runc, Some("DISABLE_KATA=true")));
        }
        match truthy(use_kata) {
            Some(true) => Ok((Runtime::Kata, Some("USE_KATA=true"))),
            Some(false) => Ok((Runtime::Runc, Some("USE_KATA=false"))),
            // Nothing set: nodes that run containers isolate them with Kata,
            // as before. A controller runs none, so the value is unused there.
            None if runs_containers => Ok((Runtime::Kata, None)),
            None => Ok((Runtime::Runc, None)),
        }
    }
}

impl std::str::FromStr for Runtime {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "kata" => Ok(Runtime::Kata),
            "gvisor" => Ok(Runtime::Gvisor),
            "runc" => Ok(Runtime::Runc),
            other => Err(format!(
                "Unknown RUNTIME '{}' (expected 'kata', 'gvisor' or 'runc')",
                other
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NetworkMode {
    /// A macvlan network per user on the node's LAN (the garage).
    Macvlan,
    /// nerdctl's default bridge with published ports (dev mode).
    Bridge,
    /// A point-to-point link and a /32 route per sandbox (cloud servers).
    Routed,
}

impl NetworkMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            NetworkMode::Macvlan => "macvlan",
            NetworkMode::Bridge => "bridge",
            NetworkMode::Routed => "routed",
        }
    }

    pub fn is_routed(&self) -> bool {
        matches!(self, NetworkMode::Routed)
    }

    pub fn is_bridge(&self) -> bool {
        matches!(self, NetworkMode::Bridge)
    }
}

impl std::str::FromStr for NetworkMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "bridge" => Ok(NetworkMode::Bridge),
            "macvlan" => Ok(NetworkMode::Macvlan),
            "routed" => Ok(NetworkMode::Routed),
            other => Err(format!(
                "Unknown NETWORK_MODE '{}' (expected 'macvlan', 'routed' or 'bridge')",
                other
            )),
        }
    }
}

/// Apply the `--dev` preset: every value is a *default* — anything already
/// set in the environment wins, so a dev.env file can still override.
///
/// What dev mode means:
///   - no WireGuard: every caller is the dev user (DEV_MODE=true)
///   - no NATS, no pfSense/HAProxy, plain runc, no macvlan, no ingress
///   - bridge networking with published ports
///   - API on 127.0.0.1:8001 — trust everyone who can reach the port
///   - schema + dev user/garage/node seeded on startup
pub fn apply_dev_preset() {
    let defaults: &[(&str, &str)] = &[
        ("DEV_MODE", "true"),
        ("NORDKRAFT_MODE", "hybrid"),
        ("NODE_ID", "dev-node"),
        ("NATS_ENABLED", "false"),
        ("RUNTIME", "runc"),
        ("NETWORK_MODE", "bridge"),
        ("INGRESS_ENABLED", "false"),
        ("CUSTOM_DOMAINS_ENABLED", "false"),
        ("QUOTA_ENFORCED", "false"),
        ("VOLUME_QUOTA", "off"),
        ("BIND_ADDRESS", "127.0.0.1"),
        ("BIND_PORT", "8001"),
        ("ADMIN_API_KEY", "dev"),
        ("CONTAINER_RESTART_POLICY", "no"),
        ("CONTAINER_STOP_TIMEOUT", "5"),
        (
            "DATABASE_URL",
            "postgres://nordkraft:nordkraft@localhost/nordkraft",
        ),
    ];
    for (k, v) in defaults {
        if env::var(k).map(|s| s.is_empty()).unwrap_or(true) {
            env::set_var(k, v);
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OperationMode {
    Controller,
    Agent,
    Hybrid,
}

impl OperationMode {
    /// Check if this mode can run containers (agent or hybrid)
    pub fn is_agent(&self) -> bool {
        matches!(self, OperationMode::Agent | OperationMode::Hybrid)
    }
}

impl std::str::FromStr for OperationMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "controller" => Ok(OperationMode::Controller),
            "agent" => Ok(OperationMode::Agent),
            "hybrid" => Ok(OperationMode::Hybrid),
            _ => Ok(OperationMode::Hybrid), // Default fallback
        }
    }
}

pub fn init_config() -> AppConfig {
    let mode: OperationMode = env::var("NORDKRAFT_MODE")
        .unwrap_or_else(|_| "hybrid".to_string())
        .parse()
        .unwrap_or(OperationMode::Hybrid);

    let (runtime, legacy) = match Runtime::resolve(
        env::var("RUNTIME").ok().as_deref(),
        env::var("USE_KATA").ok().as_deref(),
        env::var("DISABLE_KATA").ok().as_deref(),
        mode.is_agent(),
    ) {
        Ok(resolved) => resolved,
        Err(e) => {
            // No logger yet, and no safe default: stop here.
            eprintln!("FATAL: {e}");
            std::process::exit(1);
        }
    };
    if let Some(var) = legacy {
        eprintln!(
            "WARNING: {var} is deprecated; set RUNTIME={} instead. \
             The old variable is read for one more release.",
            runtime.as_str()
        );
    }

    AppConfig {
        // Core configuration
        dev_mode: env::var("DEV_MODE")
            .unwrap_or_else(|_| "false".to_string())
            .parse()
            .unwrap_or(false),
        dev_user_public_key: env::var("DEV_USER_PUBLIC_KEY")
            .unwrap_or_else(|_| "dev_key_placeholder".to_string()),
        database_url: env::var("DATABASE_URL")
            .unwrap_or_else(|_| "postgresql://garage_user@localhost:5432/garage_cloud".to_string()),

        // Node configuration
        mode,
        node_id: env::var("NODE_ID").unwrap_or_else(|_| {
            if let Ok(hostname) = env::var("HOSTNAME") {
                format!("node-{}", hostname)
            } else {
                "node-1".to_string()
            }
        }),
        bind_address: env::var("BIND_ADDRESS").unwrap_or_else(|_| "127.0.0.1".to_string()),
        bind_port: env::var("BIND_PORT")
            .unwrap_or_else(|_| "8001".to_string())
            .parse()
            .unwrap_or(8001),
        heartbeat_interval_seconds: env::var("HEARTBEAT_INTERVAL")
            .unwrap_or_else(|_| "30".to_string())
            .parse()
            .unwrap_or(30),

        // NATS configuration
        nats_url: env::var("NATS_URL").unwrap_or_else(|_| "nats://127.0.0.1:4222".to_string()),
        nats_enabled: env::var("NATS_ENABLED")
            .unwrap_or_else(|_| "true".to_string())
            .parse()
            .unwrap_or(true),
        nats_reconnect_attempts: env::var("NATS_RECONNECT_ATTEMPTS")
            .unwrap_or_else(|_| "10".to_string())
            .parse()
            .unwrap_or(10),
        nats_reconnect_delay_ms: env::var("NATS_RECONNECT_DELAY_MS")
            .unwrap_or_else(|_| "5000".to_string())
            .parse()
            .unwrap_or(5000),

        // Legacy HTTP fallback
        controller_url: env::var("CONTROLLER_URL").ok(),
        cluster_state_broadcast_interval: env::var("CLUSTER_STATE_BROADCAST_INTERVAL")
            .unwrap_or_else(|_| "60".to_string())
            .parse()
            .unwrap_or(60),

        // Agent networking - for setting up return routes
        controller_internal_ip: env::var("CONTROLLER_INTERNAL_IP")
            .unwrap_or_else(|_| "10.0.0.200".to_string()),
        agent_interface: env::var("AGENT_INTERFACE").unwrap_or_else(|_| "eth0".to_string()),
        vpn_network: env::var("VPN_NETWORK").unwrap_or_else(|_| "172.20.0.0/16".to_string()),
        container_network: env::var("CONTAINER_NETWORK")
            .unwrap_or_else(|_| "172.21.0.0/16".to_string()),
        local_network: env::var("LOCAL_NETWORK").unwrap_or_else(|_| "10.0.0.0/24".to_string()),

        // ACME/Let's Encrypt configuration
        acme_account_name: env::var("ACME_ACCOUNT_NAME")
            .unwrap_or_else(|_| "letsencrypt-production".to_string()),
        acme_http01_webrootfolder: env::var("ACME_HTTP01_WEBROOTFOLDER")
            .unwrap_or_else(|_| "/var/www/acme".to_string()),

        // Container runtime configuration
        container_runtime: env::var("CONTAINER_RUNTIME").unwrap_or_else(|_| "nerdctl".to_string()),
        runtime,
        kata_runtime_class: env::var("KATA_RUNTIME_CLASS")
            .unwrap_or_else(|_| "io.containerd.kata.v2".to_string()),
        runsc_path: env::var("RUNSC_PATH")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "/usr/local/bin/runsc".to_string()),
        container_restart_policy: env::var("CONTAINER_RESTART_POLICY")
            .unwrap_or_else(|_| "unless-stopped".to_string()),

        // Admin API security
        admin_api_key: env::var("ADMIN_API_KEY")
            .expect("ADMIN_API_KEY must be set — generate one with: openssl rand -hex 32"),
        admin_allowed_ips: env::var("ADMIN_ALLOWED_IPS")
            .unwrap_or_else(|_| "127.0.0.1,172.20.0.254".to_string())
            .split(',')
            .map(|s| s.trim().to_string())
            .collect(),
        wg_interface: env::var("WG_INTERFACE").unwrap_or_else(|_| "wg0".to_string()),
        vpn_deny_mode: env::var("VPN_DENY_MODE").unwrap_or_else(|_| "drop".to_string()),
        wg_keep_stray_peers: env::var("WG_KEEP_STRAY_PEERS")
            .unwrap_or_else(|_| "false".to_string())
            .parse()
            .unwrap_or(false),

        // Quota enforcement — default OFF for self-hosted, ON for cloud.nordkraft.io
        quota_enforced: env::var("QUOTA_ENFORCED")
            .unwrap_or_else(|_| "false".to_string())
            .parse()
            .unwrap_or(false),
        volume_quota: env::var("VOLUME_QUOTA")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(crate::services::volume_quota::QuotaMode::Auto),
        rootfs_snapshotter: env::var("ROOTFS_SNAPSHOTTER")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty()),
        node_disk_reserve_percent: env::var("NODE_DISK_RESERVE_PERCENT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10),
        node_rootfs_size_mb: env::var("NODE_ROOTFS_SIZE_MB")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4096),

        // Networking — macvlan unless told otherwise
        network_mode: match env::var("NETWORK_MODE")
            .ok()
            .filter(|v| !v.trim().is_empty())
        {
            None => NetworkMode::Macvlan,
            // A typo must not quietly become another network model.
            Some(v) => v.trim().parse().unwrap_or_else(|e| {
                eprintln!("FATAL: {e}");
                std::process::exit(1);
            }),
        },
        egress_address: env::var("EGRESS_ADDRESS")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .inspect(|s| {
                if s.parse::<std::net::Ipv4Addr>().is_err() {
                    eprintln!("FATAL: EGRESS_ADDRESS '{s}' is not an IPv4 address");
                    std::process::exit(1);
                }
            }),
        bridge_publish_addr: env::var("BRIDGE_PUBLISH_ADDR")
            .unwrap_or_else(|_| "0.0.0.0".to_string()),
        public_host: env::var("PUBLIC_HOST").ok().filter(|s| !s.is_empty()),
        container_stop_timeout: env::var("CONTAINER_STOP_TIMEOUT")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30),
        containerd_socket: env::var("CONTAINERD_SOCKET")
            .unwrap_or_else(|_| "/run/containerd/containerd.sock".to_string()),
        containerd_namespace: env::var("CONTAINERD_NAMESPACE")
            .unwrap_or_else(|_| "default".to_string()),
        volume_restore_max_bytes: env::var("VOLUME_RESTORE_MAX_BYTES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20 * 1024 * 1024 * 1024),
        signup_api_url: env::var("SIGNUP_API_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:8000".to_string()),
        account_deletion_grace_days: env::var("ACCOUNT_DELETION_GRACE_DAYS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(14),
        account_deletion_auto_purge: env::var("ACCOUNT_DELETION_AUTO_PURGE")
            .map(|v| !(v == "false" || v == "0"))
            .unwrap_or(true),
        account_deletion_interval_seconds: env::var("ACCOUNT_DELETION_INTERVAL")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(600),
        energy_enabled: env::var("ENERGY_ENABLED")
            .map(|v| !(v == "false" || v == "0"))
            .unwrap_or(true),
        energy_sample_interval_seconds: env::var("ENERGY_SAMPLE_INTERVAL")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(|v: u64| v.max(10))
            .unwrap_or(60),
        monitoring_enabled: env::var("MONITORING_ENABLED")
            .map(|v| !(v == "false" || v == "0"))
            .unwrap_or(true),
        monitoring_sample_interval_seconds: env::var("MONITORING_SAMPLE_INTERVAL")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(|v: u64| v.clamp(30, 600))
            .unwrap_or(60),
        monitoring_alerts: env::var("MONITORING_ALERTS")
            .map(|v| !(v == "false" || v == "0"))
            .unwrap_or(true),
        energy_price_area: env::var("ENERGY_PRICE_AREA")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "DK1".to_string()),
        energinet_api_url: env::var("ENERGINET_API_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| crate::services::energy::energinet::DEFAULT_API_URL.to_string()),
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::Runtime;

    #[test]
    fn explicit_runtime_wins_over_the_old_variables() {
        let r = Runtime::resolve(Some("gvisor"), Some("true"), Some("true"), true);
        assert_eq!(r, Ok((Runtime::Gvisor, None)));
        let r = Runtime::resolve(Some(" RunC "), None, None, true);
        assert_eq!(r, Ok((Runtime::Runc, None)));
    }

    #[test]
    fn unknown_runtime_is_an_error_not_a_default() {
        assert!(Runtime::resolve(Some("gvisr"), None, None, true).is_err());
        assert!(Runtime::resolve(Some("docker"), Some("true"), None, true).is_err());
    }

    #[test]
    fn old_variables_are_still_read() {
        let r = Runtime::resolve(None, Some("true"), Some("true"), true);
        assert_eq!(r, Ok((Runtime::Runc, Some("DISABLE_KATA=true"))));
        let r = Runtime::resolve(None, Some("true"), None, false);
        assert_eq!(r, Ok((Runtime::Kata, Some("USE_KATA=true"))));
        let r = Runtime::resolve(None, Some("false"), None, true);
        assert_eq!(r, Ok((Runtime::Runc, Some("USE_KATA=false"))));
        // an empty RUNTIME counts as unset
        let r = Runtime::resolve(Some(""), None, Some("true"), true);
        assert_eq!(r, Ok((Runtime::Runc, Some("DISABLE_KATA=true"))));
    }

    #[test]
    fn nothing_set_means_kata_where_containers_run() {
        assert_eq!(
            Runtime::resolve(None, None, None, true),
            Ok((Runtime::Kata, None))
        );
        assert_eq!(
            Runtime::resolve(None, None, None, false),
            Ok((Runtime::Runc, None))
        );
    }
}
