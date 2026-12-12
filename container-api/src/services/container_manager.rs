// container_manager.rs - nerdctl/containerd operations with Kata support
//
// nerdctl/containerd + Kata Containers
//
// NETWORK ARCHITECTURE (Jan 2025 - Pure Macvlan):
// ===============================================
// Pure macvlan dual-stack for direct IP access
//
//   Macvlan (per-user):
//     nk-macvlan-{slot} → 172.21.{slot}.0/24 (IPv4) + SLAAC (IPv6)
//     - Static IPv4: controller allocates)
//     - SLAAC IPv6:  router assigns)
//     - Parent interface: set by env

use crate::config::{AppConfig, NetworkMode, Runtime};
use crate::models::SandboxSpec;
use crate::models::{ContainerInfo, PortMapping, PortSpec, RegistryAuth};
use crate::services::macvlan_manager::MacvlanManager;
use crate::services::nats_service::{NatsMessage, NatsService, NatsSubjects};
use crate::services::persistence::PersistenceManager;
use crate::services::routed_network::RoutedNetwork;
use std::collections::HashMap;
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

// ============= DEPLOY EVENT CHANNEL =============

/// Lightweight deploy lifecycle event sent via mpsc channel.
/// Non-blocking fire-and-forget — never slows down the deploy.
#[derive(Debug, Clone)]
pub struct DeployPhaseEvent {
    pub container_name: String,
    pub phase: String,
    pub message: String,
    pub success: bool,
}

/// Channel sender type for deploy events.
/// 256 buffer = plenty for a full deploy lifecycle (~6-8 events).
pub type DeployEventTx = mpsc::Sender<DeployPhaseEvent>;

/// Emit a deploy event. Non-blocking — silently drops if channel is full or closed.
/// Write a Docker-style credential store holding exactly one registry entry into a
/// private throwaway directory, for a single `nerdctl run`. The returned path is
/// passed as DOCKER_CONFIG and removed by the caller afterwards.
async fn write_pull_credentials(
    auth: &RegistryAuth,
) -> Result<std::path::PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    use base64::Engine as _;
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("nk-pull-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir(&dir).await?;
    tokio::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).await?;

    let token = base64::engine::general_purpose::STANDARD
        .encode(format!("{}:{}", auth.username, auth.password));
    let config = serde_json::json!({ "auths": { auth.host.clone(): { "auth": token } } });

    let path = dir.join("config.json");
    tokio::fs::write(&path, serde_json::to_vec(&config)?).await?;
    tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await?;
    Ok(dir)
}

/// The one line of a nerdctl failure that says why: nerdctl dumps progress
/// bars and ANSI codes around it.
fn clean_runtime_error(stderr: &str) -> String {
    stderr
        .lines()
        .rfind(|l| l.contains("level=fatal") || l.contains("level=error") || l.contains("FATA"))
        .map(|l| {
            // Strip nerdctl log prefix: time="..." level=fatal msg="..."
            if let Some(msg_start) = l.find("msg=\"") {
                let msg = &l[msg_start + 5..];
                msg.trim_end_matches('"').to_string()
            } else {
                l.to_string()
            }
        })
        .unwrap_or_else(|| {
            let first = stderr
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("Unknown error");
            first.chars().take(200).collect()
        })
}

/// One mount of a container, as `nerdctl inspect` reports it.
#[derive(Debug, Clone, serde::Deserialize)]
struct MountPoint {
    #[serde(rename = "Type")]
    kind: String,
    #[serde(rename = "Source")]
    source: String,
    #[serde(rename = "Destination")]
    destination: String,
}

/// A container path without its trailing slash (`/data/` and `/data` are one path).
fn norm_path(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

/// The host directory of the anonymous volume mounted at `dest`, if there is one.
fn anonymous_volume_source(mounts: &[MountPoint], dest: &str) -> Option<String> {
    let dest = norm_path(dest);
    mounts
        .iter()
        .find(|m| m.kind == "volume" && norm_path(&m.destination) == dest)
        .map(|m| m.source.clone())
}

async fn dir_is_empty(path: &str) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let mut rd = tokio::fs::read_dir(path).await?;
    Ok(rd.next_entry().await?.is_none())
}

/// Copy everything under `src` into `dst`, owners and modes included: the
/// image volume belongs to whatever user the image runs as.
async fn copy_tree(src: &str, dst: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let out = tokio::process::Command::new("cp")
        .args(["-a", &format!("{}/.", src.trim_end_matches('/')), dst])
        .output()
        .await?;
    if !out.status.success() {
        return Err(format!(
            "copying {} into {}: {}",
            src,
            dst,
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(())
}

/// OCI architecture name for a Rust `target_arch`.
fn oci_arch(rust_arch: &str) -> &str {
    match rust_arch {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "powerpc64" => "ppc64le",
        other => other,
    }
}

fn host_oci_arch() -> &'static str {
    oci_arch(std::env::consts::ARCH)
}

/// User-facing message when an image (`os/arch`, e.g. `linux/arm64`) can't run
/// on this node; None when it matches or the platform is unknown.
fn arch_mismatch_message(image_platform: &str, host_arch: &str) -> Option<String> {
    let image_arch = image_platform
        .rsplit('/')
        .next()
        .unwrap_or(image_platform)
        .trim();
    if image_arch.is_empty() || image_arch == "unknown" || image_arch == host_arch {
        return None;
    }
    Some(format!(
        "Wrong architecture: image is {image_platform}, this node is linux/{host_arch}. \
         Rebuild with --platform linux/{host_arch} \
         (e.g. nerdctl build --platform linux/{host_arch} ...)"
    ))
}

/// One-line reason for a container that exited right after start.
fn start_failure_message(exit_code: &str, logs: &str) -> String {
    let tail: Vec<&str> = logs
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let tail = tail[tail.len().saturating_sub(3)..].join(" | ");
    let code = if exit_code.is_empty() {
        String::new()
    } else {
        format!(" (exit code {exit_code})")
    };
    if tail.is_empty() {
        format!("Container exited right after start{code} with no output")
    } else {
        let tail: String = tail.chars().take(300).collect();
        format!("Container exited right after start{code}: {tail}")
    }
}

fn emit(
    tx: &Option<DeployEventTx>,
    container_name: &str,
    phase: &str,
    message: &str,
    success: bool,
) {
    if let Some(tx) = tx {
        let _ = tx.try_send(DeployPhaseEvent {
            container_name: container_name.to_string(),
            phase: phase.to_string(),
            message: message.to_string(),
            success,
        });
    }
}

/// One published port in bridge mode (stored as the app_published label).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PublishedPort {
    pub port: u16,
    pub host_port: u16,
    pub protocol: String,
}

fn bridge_url(host: &str, host_port: u16, protocol: &str) -> String {
    match (host_port, protocol) {
        (80, "tcp") => format!("http://{}", host),
        (p, "tcp") => format!("http://{}:{}", host, p),
        (p, proto) => format!("{}:{}/{}", host, p, proto),
    }
}

/// Requested host port if it is free (not a listening socket, not published
/// by another Nordkraft container, not already taken in this deploy),
/// otherwise the first free port in 30000–39999. A nerdctl publish is an
/// iptables rule, not a socket, so the bind test alone is not enough.
fn pick_host_port(
    addr: &str,
    wanted: u16,
    taken: &[PublishedPort],
    published_elsewhere: &std::collections::HashSet<u16>,
) -> u16 {
    let in_use =
        |p: u16| taken.iter().any(|t| t.host_port == p) || published_elsewhere.contains(&p);
    let free = |p: u16| std::net::TcpListener::bind((addr, p)).is_ok();
    if !in_use(wanted) && free(wanted) {
        return wanted;
    }
    (30000u16..40000)
        .find(|&p| !in_use(p) && free(p))
        .unwrap_or(wanted)
}

/// Does the runtime still know a container by this name or id?
async fn container_exists(runtime_binary: &str, container: &str) -> bool {
    tokio::process::Command::new(runtime_binary)
        .args(["inspect", "--format", "{{.Id}}", container])
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// `rm -f` a container and make sure it is gone.
///
/// One `nerdctl rm -f` is not always enough: under gVisor it kills a running
/// container and exits 0, yet leaves the container behind as "Exited (137)".
/// Removing that stopped container then works. So: remove, look, and remove
/// again if it is still there. `Err` carries what the runtime said last.
pub async fn force_remove(
    runtime_binary: &str,
    container: &str,
    volumes: bool,
) -> Result<(), String> {
    let mut args = vec!["rm", "-f"];
    if volumes {
        args.push("-v");
    }
    args.push(container);

    let mut last = String::new();
    for attempt in 0..3u64 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(300 * attempt)).await;
        }
        match tokio::process::Command::new(runtime_binary)
            .args(&args)
            .output()
            .await
        {
            Ok(out) => last = String::from_utf8_lossy(&out.stderr).trim().to_string(),
            Err(e) => return Err(format!("{runtime_binary} could not be run: {e}")),
        }
        if !container_exists(runtime_binary, container).await {
            if attempt > 0 {
                debug!("{container}: gone after {} removals", attempt + 1);
            }
            return Ok(());
        }
    }
    Err(if last.is_empty() {
        "still present after three removals".to_string()
    } else {
        last
    })
}

/// The resolvers a sandbox is started with. An installation with an egress
/// server resolves through it and nowhere else: that is where names are
/// steered and logged. Without one, public resolvers as before.
pub fn sandbox_resolvers(egress_address: Option<&str>) -> Vec<String> {
    match egress_address {
        Some(egress) => vec![egress.to_string()],
        None => vec!["8.8.8.8".to_string(), "8.8.4.4".to_string()],
    }
}

/// Label that records which runtime a container was created with.
pub const RUNTIME_LABEL: &str = "nordkraft.runtime";

/// The `nerdctl run` arguments that select the runtime.
///
/// gVisor is given as the path to `runsc`, which runs it under containerd's
/// ordinary shim. gVisor's own shim (`io.containerd.runsc.v1`) cannot open
/// the `binary://` log address nerdctl gives every detached container.
pub fn runtime_args(runtime: Runtime, kata_class: &str, runsc_path: &str) -> Vec<String> {
    match runtime {
        Runtime::Kata => vec!["--runtime".to_string(), kata_class.to_string()],
        Runtime::Gvisor => vec!["--runtime".to_string(), runsc_path.to_string()],
        Runtime::Runc => Vec::new(),
    }
}

pub struct ContainerManager {
    runtime_binary: String, // "nerdctl" or "podman"
    runtime: Runtime,
    kata_runtime_class: String,
    runsc_path: String,
    restart_policy: String,
    persistence: PersistenceManager,
    macvlan: MacvlanManager,
    routed: RoutedNetwork,
    network_mode: NetworkMode,
    /// The installation's egress server; sandboxes resolve through it.
    egress_address: Option<String>,
    bridge_publish_addr: String,
    public_host: Option<String>,
    stop_timeout: u32,
    /// `nerdctl --snapshotter` for new containers (None = containerd default).
    rootfs_snapshotter: Option<String>,
}

impl ContainerManager {
    pub fn new(config: &AppConfig) -> Self {
        // The runtime is an explicit choice. A node that runs containers
        // either provides it or refuses to start: there is no fallback to a
        // weaker runtime, because nobody would notice it had happened.
        let runtime = config.runtime;
        if config.mode.is_agent() {
            if let Err(problem) = Self::check_runtime(config) {
                error!(
                    "❌ RUNTIME={} cannot be provided: {problem}",
                    runtime.as_str()
                );
                error!("   Fix the node, or choose another runtime with RUNTIME=kata|gvisor|runc");
                std::process::exit(1);
            }
            match runtime {
                Runtime::Kata => {
                    info!("🛡️ Runtime: kata (a micro-VM per container)");
                    log_kata_setup_status();
                }
                Runtime::Gvisor => info!(
                    "🛡️ Runtime: gvisor (a user-space kernel per container, {})",
                    config.runsc_path
                ),
                Runtime::Runc => {
                    warn!("⚠️ Runtime: runc (plain containers, no sandbox around them)")
                }
            }
        }

        match &config.rootfs_snapshotter {
            Some(s) => {
                info!("💽 Rootfs snapshotter: {s} (fixed-size writable layer per container)")
            }
            None => info!("💽 Rootfs snapshotter: containerd default (no per-container limit)"),
        }

        Self {
            runtime_binary: config.container_runtime.clone(),
            runtime,
            kata_runtime_class: config.kata_runtime_class.clone(),
            runsc_path: config.runsc_path.clone(),
            restart_policy: config.container_restart_policy.clone(),
            persistence: PersistenceManager::new(config.volume_quota),
            macvlan: MacvlanManager::with_defaults(),
            routed: RoutedNetwork::default(),
            network_mode: config.network_mode,
            egress_address: config.egress_address.clone(),
            bridge_publish_addr: config.bridge_publish_addr.clone(),
            public_host: config.public_host.clone(),
            stop_timeout: config.container_stop_timeout,
            rootfs_snapshotter: config.rootfs_snapshotter.clone(),
        }
    }

    /// Probe the quota backend and re-apply every volume's limit from its
    /// sidecar. Called once at agent start.
    pub async fn reconcile_volume_quotas(&self) {
        self.persistence.reconcile_quotas().await;
    }

    /// The CNI network a user's containers are attached to in this node's
    /// network mode (its name is also the directory of the IPAM state).
    fn network_name_for_slot(&self, user_slot: i32) -> String {
        if self.network_mode.is_routed() {
            self.routed.network_name_for_slot(user_slot)
        } else {
            self.macvlan.network_name_for_slot(user_slot)
        }
    }

    /// True when containers live behind nerdctl's default bridge with
    /// published ports instead of on a per-tenant macvlan.
    pub fn is_bridge(&self) -> bool {
        self.network_mode.is_bridge()
    }

    /// Host address a published port is reachable on (bridge mode only).
    pub fn publish_host(&self) -> &str {
        if let Some(h) = &self.public_host {
            return h;
        }
        if self.bridge_publish_addr == "0.0.0.0" {
            "127.0.0.1"
        } else {
            &self.bridge_publish_addr
        }
    }

    /// The runtime this node isolates containers with.
    pub fn runtime(&self) -> Runtime {
        self.runtime
    }

    /// Can this node provide the configured runtime? `Err` says what is missing.
    fn check_runtime(config: &AppConfig) -> Result<(), String> {
        match config.runtime {
            Runtime::Runc => Ok(()),
            Runtime::Kata => {
                if Self::check_kata_available(&config.container_runtime) {
                    Ok(())
                } else {
                    Err("Kata is not installed (no /opt/kata/bin/kata-runtime, \
                         and /etc/containerd/config.toml does not register it)"
                        .to_string())
                }
            }
            Runtime::Gvisor => {
                let path = &config.runsc_path;
                if !std::path::Path::new(path).is_file() {
                    return Err(format!("{path} does not exist (RUNSC_PATH)"));
                }
                match std::process::Command::new(path).arg("--version").output() {
                    Ok(out) if out.status.success() => Ok(()),
                    Ok(out) => Err(format!(
                        "`{path} --version` failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    )),
                    Err(e) => Err(format!("{path} cannot be run: {e}")),
                }
            }
        }
    }

    /// Check if Kata runtime is available
    fn check_kata_available(_runtime: &str) -> bool {
        // Check if kata-runtime binary exists
        if std::path::Path::new("/opt/kata/bin/kata-runtime").exists() {
            return true;
        }

        // Check if containerd has Kata configured
        if let Ok(content) = std::fs::read_to_string("/etc/containerd/config.toml") {
            if content.contains("io.containerd.kata") {
                return true;
            }
        }

        false
    }

    /// Deploy secure container
    ///
    /// Network architecture:
    /// - Macvlan network (dual-stack): nk-macvlan-{slot} → IPv4 (static) + IPv6 (SLAAC)
    #[allow(clippy::too_many_arguments)]
    pub async fn deploy_secure_container(
        &self,
        owner_pubkey: &str,
        tenant_id: &str,
        user_subnet: &str, // e.g., "172.21.1.0/24" - informational
        image: &str,
        ports: Option<Vec<PortSpec>>,
        command: Option<Vec<String>>,
        env_vars: Option<HashMap<String, String>>,
        cpu_limit: Option<f32>,
        memory_limit: Option<String>,
        user_slot: Option<i32>,
        enable_persistence: bool,
        volume_path: Option<String>,
        volume_size: Option<String>, // disk limit, e.g. "1g" (None = platform default)
        allocated_ip: Option<String>, // IPv4 from controller
        container_name: Option<String>,
        enable_ipv6: bool,
        registry_auth: Option<RegistryAuth>, // scoped pull credentials, tenant's own registry only
        sandbox: Option<SandboxSpec>,        // per-container lifecycle + labels
        event_tx: Option<DeployEventTx>,
    ) -> Result<
        (
            String,
            Option<String>,
            String,
            Vec<PortSpec>,
            Option<String>,
        ),
        Box<dyn std::error::Error + Send + Sync>,
    > {
        // Generate container name
        let container_name = container_name.unwrap_or_else(|| {
            format!(
                "nk-{}-{}",
                &tenant_id[..8.min(tenant_id.len())],
                &uuid::Uuid::new_v4().to_string()[..8]
            )
        });

        // The controller already enforced this; the agent checks independently.
        if let Err(e) = crate::services::image_policy::validate_image_source(image, user_subnet) {
            error!("🚫 Image policy refused pull for {}: {}", tenant_id, e);
            emit(&event_tx, &container_name, "failed", &e, false);
            return Err(e.into());
        }

        let bridge = self.is_bridge();
        let routed = self.network_mode.is_routed();
        let user_slot = user_slot.ok_or("user_slot required for network allocation")?;

        if routed && enable_ipv6 {
            let msg = "IPv6 is not available on this node (routed networking is IPv4 only)";
            emit(&event_tx, &container_name, "failed", msg, false);
            return Err(msg.into());
        }

        if bridge {
            emit(
                &event_tx,
                &container_name,
                "network",
                "Using bridge network with published ports",
                true,
            );
        } else if routed {
            emit(
                &event_tx,
                &container_name,
                "network",
                "Setting up the routed link for the sandbox",
                true,
            );
            self.routed.ensure_network_for_slot(user_slot).await?;
            // The user's range must be in the worker ruleset before the
            // sandbox exists. No ruleset, no sandbox.
            if let Err(e) = crate::services::worker_ruleset::reconcile_now().await {
                let msg = format!("worker ruleset could not be applied: {e}");
                error!("🚫 {msg}");
                emit(&event_tx, &container_name, "failed", &msg, false);
                return Err(msg.into());
            }
        } else {
            emit(
                &event_tx,
                &container_name,
                "network",
                "Setting up macvlan network for slot",
                true,
            );

            // ========== MACVLAN NETWORK (DUAL-STACK) ==========
            // Verify interface setup on first deploy
            if let Err(e) = self.macvlan.verify_setup().await {
                warn!("Interface verification failed: {} - continuing anyway", e);
            }

            self.macvlan.ensure_network_for_slot(user_slot).await?;
        }

        // Build command args
        let sandbox = sandbox.unwrap_or_default();
        let restart = sandbox
            .lifecycle
            .restart
            .as_deref()
            .and_then(crate::models::restart_policy_flag)
            .map(str::to_string)
            .unwrap_or_else(|| self.restart_policy.clone());
        // Global nerdctl flags go before the subcommand. The snapshotter
        // decides where the container's own writes land: with "erofs" the
        // writable layer is a fixed-size block file (see setup/VOLUME_QUOTAS.md).
        let mut args: Vec<String> = Vec::new();
        if let Some(s) = &self.rootfs_snapshotter {
            args.extend(["--snapshotter".to_string(), s.clone()]);
        }
        args.extend([
            "run".to_string(),
            "-d".to_string(),
            "--name".to_string(),
            container_name.clone(),
            "--restart".to_string(),
            restart,
            "--stop-timeout".to_string(),
            self.stop_timeout.to_string(),
        ]);

        // ========== NETWORK CONFIGURATION ==========
        let allocated_ip = if bridge {
            // Bridge: nerdctl's default network, ports published on the host.
            // The controller-allocated IP is recorded but not enforced.
            args.extend_from_slice(&["--network".to_string(), "bridge".to_string()]);
            // Host port = the requested port if free, otherwise a free one from
            // the ephemeral range, so several containers can publish :80.
            let mut published: Vec<PublishedPort> = Vec::new();
            let elsewhere = self.host_ports_in_use().await;
            for p in ports.iter().flatten() {
                let proto = p.protocol.to_lowercase();
                let host_port =
                    pick_host_port(&self.bridge_publish_addr, p.port, &published, &elsewhere);
                let spec = if proto == "udp" {
                    format!("{}:{}:{}/udp", self.bridge_publish_addr, host_port, p.port)
                } else {
                    format!("{}:{}:{}", self.bridge_publish_addr, host_port, p.port)
                };
                args.extend_from_slice(&["-p".to_string(), spec]);
                published.push(PublishedPort {
                    port: p.port,
                    host_port,
                    protocol: proto,
                });
            }
            if !published.is_empty() {
                let json = serde_json::to_string(&published).unwrap_or_default();
                args.extend_from_slice(&["--label".to_string(), format!("app_published={}", json)]);
            }
            info!(
                "📡 Bridge network: published {:?} on {}",
                published
                    .iter()
                    .map(|p| format!("{}->{}", p.host_port, p.port))
                    .collect::<Vec<_>>(),
                self.bridge_publish_addr
            );
            allocated_ip.unwrap_or_default()
        } else if routed {
            // One point-to-point link to this node, with the allocated address.
            let allocated_ip = allocated_ip.ok_or("allocated_ip required for routed networking")?;
            args.extend(
                self.routed
                    .get_network_args_with_ipv4(user_slot, &allocated_ip),
            );
            info!(
                "📡 Routed: {} with IPv4 {} on a link of its own",
                self.routed.network_name_for_slot(user_slot),
                allocated_ip
            );
            allocated_ip
        } else {
            // Attach to macvlan with static IPv4 + IPv6 SLAAC
            let allocated_ip = allocated_ip.ok_or("allocated_ip required for macvlan")?;
            let network_args = self
                .macvlan
                .get_network_args_with_ipv4(user_slot, &allocated_ip);
            args.extend(network_args);

            info!(
                "📡 Macvlan dual-stack: {} with IPv4 {} + IPv6 SLAAC",
                self.macvlan.network_name_for_slot(user_slot),
                allocated_ip
            );
            allocated_ip
        };

        args.extend(runtime_args(
            self.runtime,
            &self.kata_runtime_class,
            &self.runsc_path,
        ));

        // Labels for ownership tracking
        args.extend_from_slice(&[
            "--label".to_string(),
            format!("owner_pubkey={}", owner_pubkey),
            "--label".to_string(),
            format!("tenant_id={}", tenant_id),
            "--label".to_string(),
            "managed_by=nordkraft".to_string(),
            "--label".to_string(),
            format!("app_image={}", image),
            "--label".to_string(),
            format!("created_at={}", chrono::Utc::now().to_rfc3339()),
            "--label".to_string(),
            format!("user_slot={}", user_slot),
            "--label".to_string(),
            format!("user_subnet={}", user_subnet),
            "--label".to_string(),
            format!("{}={}", RUNTIME_LABEL, self.runtime.as_str()),
        ]);
        // Lifecycle lives on the container itself (the agent has no database):
        // the reaper reads these labels. Seconds, 0 = never.
        for (key, value) in sandbox_labels(&sandbox) {
            args.extend_from_slice(&["--label".to_string(), format!("{key}={value}")]);
        }

        for resolver in sandbox_resolvers(self.egress_address.as_deref()) {
            args.extend_from_slice(&["--dns".to_string(), resolver]);
        }

        // Port handling - NOTE: With macvlan, -p is INFORMATIONAL ONLY!
        // Containers are directly on the LAN, so ports are exposed directly.
        // Only label ports that were explicitly specified by the user — no defaults.
        let final_ports = ports.unwrap_or_default();

        // Store ports in label for later retrieval (important!)
        if !final_ports.is_empty() {
            let ports_json = serde_json::to_string(&final_ports).unwrap_or_default();
            args.extend_from_slice(&["--label".to_string(), format!("app_ports={}", ports_json)]);
        }

        // Add IPv6 label if enabled (for tracking)
        if enable_ipv6 {
            args.extend_from_slice(&["--label".to_string(), "ipv6_enabled=true".to_string()]);
        }

        // Security hardening (works with both runc and Kata)
        args.extend_from_slice(&[
            "--cap-drop".to_string(),
            "ALL".to_string(),
            "--cap-add".to_string(),
            "CHOWN".to_string(),
            "--cap-add".to_string(),
            "DAC_OVERRIDE".to_string(),
            "--cap-add".to_string(),
            "FOWNER".to_string(),
            "--cap-add".to_string(),
            "SETGID".to_string(),
            "--cap-add".to_string(),
            "SETUID".to_string(),
            "--cap-add".to_string(),
            "NET_BIND_SERVICE".to_string(),
        ]);

        // Paths that get a mount of their own; image VOLUMEs skip these.
        let mut mounted_paths: Vec<String> = Vec::new();

        // Read-only filesystem unless persistence enabled
        if !enable_persistence {
            args.extend_from_slice(&[
                "--tmpfs".to_string(),
                "/tmp:rw,noexec,nosuid,size=100m".to_string(),
                "--tmpfs".to_string(),
                "/var/tmp:rw,noexec,nosuid,size=100m".to_string(),
            ]);
            mounted_paths.extend(["/tmp".to_string(), "/var/tmp".to_string()]);
        }

        // Resource limits
        args.extend_from_slice(&[
            "--cpus".to_string(),
            cpu_limit.unwrap_or(0.5).to_string(),
            "--memory".to_string(),
            memory_limit.clone().unwrap_or_else(|| "512m".to_string()),
            "--pids-limit".to_string(),
            "2000".to_string(),
        ]);

        // Environment variables
        if let Some(env) = env_vars {
            for (key, value) in env {
                args.extend_from_slice(&["-e".to_string(), format!("{}={}", key, value)]);
            }
        }

        // Persistent volume
        if enable_persistence {
            if self.runtime == Runtime::Kata {
                let (volumes_ok, issues) = validate_kata_volume_support();

                if !volumes_ok {
                    let issue_list = issues.join("\n  ");
                    return Err(format!(
                        "Cannot enable persistence with Kata - virtio-fs not properly configured:\n  {}\n\n\
                         Fix the issues above, or deploy without --persistence",
                        issue_list
                    ).into());
                }

                if !issues.is_empty() {
                    for issue in &issues {
                        warn!("{}", issue);
                    }
                }
            }

            let container_mount_path = volume_path.as_deref().unwrap_or("/data");
            let size_mb = match volume_size.as_deref() {
                None => None,
                Some(spec) => match crate::services::volume_quota::parse_size_mb(spec) {
                    Some(mb) => Some(mb),
                    None => {
                        return Err(
                            format!("invalid volume_size '{spec}' (use e.g. 1g, 512m)").into()
                        )
                    }
                },
            };

            match self
                .persistence
                .create_container_volume(user_slot as u32, &container_name, "data", size_mb)
                .await
            {
                Ok(host_volume_path) => {
                    let mount_args =
                        self.get_volume_mount_args(&host_volume_path, container_mount_path, false);
                    args.extend(mount_args);
                    mounted_paths.push(container_mount_path.to_string());

                    if self.runtime == Runtime::Kata {
                        info!(
                            "📁 Kata volume (virtio-fs validated): {} -> {}",
                            host_volume_path, container_mount_path
                        );
                    } else {
                        info!(
                            "📁 Bind mount volume: {} -> {}",
                            host_volume_path, container_mount_path
                        );
                    }
                }
                Err(e) => {
                    error!("Failed to create volume: {}", e);
                    return Err(format!("Volume creation failed: {}", e).into());
                }
            }
        }

        // Image
        // Detect private/insecure registries (IP-based, not docker.io/ghcr.io)
        let insecure_registry = !image.starts_with("docker.io/")
            && !image.starts_with("ghcr.io/")
            && !image.starts_with("registry.k8s.io/")
            && image.contains(':')
            && image.split('/').next().is_some_and(|host| {
                host.contains(':') || host.parse::<std::net::Ipv4Addr>().is_ok()
            });

        emit(
            &event_tx,
            &container_name,
            "pulling",
            &format!("Pulling image: {}", image),
            true,
        );

        // Credentials, if any, live in a private throwaway DOCKER_CONFIG dir that holds
        // exactly one registry entry, scoped to this tenant's own registry.
        let pull_config_dir = match &registry_auth {
            Some(auth) => {
                info!("🔐 Pull credentials scoped to {}", auth.host);
                Some(write_pull_credentials(auth).await?)
            }
            None => None,
        };

        // The image is pulled before the run (`run` would do it itself) so
        // that its VOLUME declarations can be read in time for the mounts.
        if let Err(e) = self
            .ensure_image(image, insecure_registry, pull_config_dir.as_deref())
            .await
        {
            if let Some(dir) = &pull_config_dir {
                let _ = tokio::fs::remove_dir_all(dir).await;
            }
            error!("Image pull failed for {}: {}", image, e);
            emit(&event_tx, &container_name, "failed", &e.to_string(), false);
            return Err(e);
        }

        // ========== IMAGE VOLUMES ==========
        // A path the image declares as VOLUME would otherwise get an anonymous
        // volume from the runtime: on the node disk, outside both quotas, and
        // left behind on upgrade. Each one no mount above covers becomes a
        // tmpfs instead, sized by the container's memory limit so it can never
        // hold more than the container may have anyway.
        let memory = memory_limit.clone().unwrap_or_else(|| "512m".to_string());
        for path in self.image_volumes(image).await {
            let path = norm_path(&path);
            if mounted_paths.iter().any(|m| norm_path(m) == path) {
                continue;
            }
            info!(
                "📦 Image volume {} → tmpfs (size={}), no anonymous volume",
                path, memory
            );
            args.extend([
                "--tmpfs".to_string(),
                format!("{path}:rw,nosuid,size={memory}"),
            ]);
        }

        if insecure_registry {
            args.push("--insecure-registry".to_string());
        }
        args.push(image.to_string());

        // Optional command override
        if let Some(cmd) = command {
            args.extend(cmd);
        }

        debug!("Running: {} {}", self.runtime_binary, args.join(" "));

        let mut cmd = tokio::process::Command::new(&self.runtime_binary);
        cmd.args(&args);
        let mut cmd = tokio::process::Command::new(&self.runtime_binary);
        cmd.args(&args);
        if let Some(dir) = &pull_config_dir {
            cmd.env("DOCKER_CONFIG", dir);
        }
        let output = cmd.output().await;

        if let Some(dir) = &pull_config_dir {
            if let Err(e) = tokio::fs::remove_dir_all(dir).await {
                warn!(
                    "Could not remove pull credential dir {}: {}",
                    dir.display(),
                    e
                );
            }
        }
        let output = output?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            error!("Container creation failed: {}", stderr);

            // nerdctl dumps progress bars + ANSI codes; keep the one line that says why
            let clean_error = clean_runtime_error(&stderr);

            emit(&event_tx, &container_name, "failed", &clean_error, false);
            return Err(stderr.into());
        }

        emit(
            &event_tx,
            &container_name,
            "created",
            "Container created, verifying network",
            true,
        );

        // ========== PLATFORM CHECK ==========
        // A single-arch image for another CPU (e.g. built on an Apple Silicon Mac)
        // pulls fine and `run -d` succeeds, but the process dies at exec with no
        // output — which used to surface as "IPv4 assignment failed".
        if let Some(platform) = self.image_platform(image).await {
            if let Some(msg) = arch_mismatch_message(&platform, host_oci_arch()) {
                error!("{} ({})", msg, image);
                emit(&event_tx, &container_name, "failed", &msg, false);
                let _ = force_remove(&self.runtime_binary, &container_name, true).await;
                return Err(msg.into());
            }
        }

        // ========== IPv4 VERIFICATION ==========
        // Get container IPv4 from the macvlan network
        let container_ip = match self.macvlan.get_container_ipv4(&container_name).await? {
            Some(ip) => ip,
            None => {
                // No IP almost always means the container already exited.
                // Capture why before `rm -f` throws the evidence away.
                let reason = self.describe_start_failure(&container_name).await;
                error!("Failed to get IPv4 from container: {}. Removing...", reason);
                emit(&event_tx, &container_name, "failed", &reason, false);
                let _ = force_remove(&self.runtime_binary, &container_name, true).await;
                return Err(reason.into());
            }
        };

        // Verify IPv4 assignment matches what we requested (macvlan only —
        // on a bridge the runtime hands out the address)
        if !bridge && container_ip != allocated_ip {
            error!(
                "🚨 IP MISMATCH! Expected {} but container got {}. \
                 This will break routing. Removing container.",
                allocated_ip, container_ip
            );
            emit(
                &event_tx,
                &container_name,
                "failed",
                &format!(
                    "IP mismatch: expected {} got {}",
                    allocated_ip, container_ip
                ),
                false,
            );
            let _ = force_remove(&self.runtime_binary, &container_name, true).await;
            return Err(format!(
                "IP assignment failed: expected {} but got {}. \
                 Possible IP conflict or exhausted subnet.",
                allocated_ip, container_ip
            )
            .into());
        }
        info!("✅ IPv4 verification passed: {}", container_ip);

        // ========== SLAAC IPv6 ==========
        // Fetch the IPv6 address ASSIGNED BY THE ROUTER (not by us)
        let final_ipv6 = if enable_ipv6 && (bridge || routed) {
            warn!("⚠️ IPv6 requested but not available in bridge mode — IPv4 only");
            None
        } else if enable_ipv6 {
            info!("🌐 Waiting for SLAAC to assign IPv6...");

            match self.macvlan.wait_for_slaac_ipv6(&container_name).await {
                Ok(Some(ipv6)) => {
                    info!("✅ IPv6 via SLAAC: {}", ipv6);
                    Some(ipv6)
                }
                Ok(None) => {
                    warn!(
                        "⚠️ IPv6 requested but SLAAC did not assign an address. \
                           Container is running with IPv4 only. \
                           Check: macvlan on physical interface, router sending RAs"
                    );
                    None
                }
                Err(e) => {
                    warn!(
                        "⚠️ Failed to get IPv6: {}. Container running with IPv4 only.",
                        e
                    );
                    None
                }
            }
        } else {
            None
        };

        info!(
            "✅ Deployed container: {} with IPv4: {}, IPv6: {:?}, runtime: {}",
            container_name,
            container_ip,
            final_ipv6,
            self.runtime.as_str()
        );

        emit(
            &event_tx,
            &container_name,
            "running",
            &format!(
                "Container running at {} (runtime: {})",
                container_ip,
                self.runtime.as_str()
            ),
            true,
        );

        // Return (name, pod_id=None, ipv4, ports, ipv6)
        Ok((container_name, None, container_ip, final_ports, final_ipv6))
    }

    /// Pull `image` unless it is already here, with the global flags and
    /// credentials the run uses.
    async fn ensure_image(
        &self,
        image: &str,
        insecure_registry: bool,
        docker_config: Option<&std::path::Path>,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let present = tokio::process::Command::new(&self.runtime_binary)
            .args(["image", "inspect", "--format", "{{.ID}}", image])
            .output()
            .await
            .map(|o| o.status.success())
            .unwrap_or(false);
        if present {
            return Ok(());
        }
        let mut args: Vec<String> = Vec::new();
        if let Some(s) = &self.rootfs_snapshotter {
            args.extend(["--snapshotter".to_string(), s.clone()]);
        }
        args.push("pull".to_string());
        if insecure_registry {
            args.push("--insecure-registry".to_string());
        }
        args.push(image.to_string());
        let mut cmd = tokio::process::Command::new(&self.runtime_binary);
        cmd.args(&args);
        if let Some(dir) = docker_config {
            cmd.env("DOCKER_CONFIG", dir);
        }
        let out = cmd.output().await?;
        if !out.status.success() {
            return Err(clean_runtime_error(&String::from_utf8_lossy(&out.stderr)).into());
        }
        Ok(())
    }

    /// Paths a local image declares as `VOLUME`, sorted.
    async fn image_volumes(&self, image: &str) -> Vec<String> {
        let out = tokio::process::Command::new(&self.runtime_binary)
            .args([
                "image",
                "inspect",
                "--format",
                "{{json .Config.Volumes}}",
                image,
            ])
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => {
                serde_json::from_slice::<Option<HashMap<String, serde_json::Value>>>(&o.stdout)
                    .ok()
                    .flatten()
                    .map(|m| {
                        let mut v: Vec<String> = m.into_keys().collect();
                        v.sort();
                        v
                    })
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    /// The mounts of a container as the runtime reports them.
    async fn container_mounts(&self, container_name: &str) -> Vec<MountPoint> {
        let out = tokio::process::Command::new(&self.runtime_binary)
            .args(["inspect", "--format", "{{json .Mounts}}", container_name])
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => {
                serde_json::from_slice::<Option<Vec<MountPoint>>>(&o.stdout)
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        }
    }

    /// Remove a container for an upgrade. Its managed volume is a bind mount
    /// and stays on disk. When `next` turns persistence on and the old
    /// container kept data in an anonymous volume at that path (an image
    /// `VOLUME` the runtime filled in because nothing was mounted there), the
    /// data is copied into the new managed volume first. Anonymous volumes go
    /// with the container (`rm -v`): without that, every upgrade left one on
    /// the node disk, outside every quota.
    pub async fn retire_for_upgrade(
        &self,
        container_name: &str,
        user_slot: Option<i32>,
        next: &crate::models::ContainerConfig,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mounts = self.container_mounts(container_name).await;
        let mut remove_volumes = true;
        if next.enable_persistence {
            let dest = next.volume_path.as_deref().unwrap_or("/data");
            if let Some(src) = anonymous_volume_source(&mounts, dest) {
                let slot = user_slot.ok_or("user_slot required to adopt an image volume")?;
                let size_mb = crate::services::volume_quota::parse_size_mb(&next.volume_size);
                let host_path = self
                    .persistence
                    .create_container_volume(slot as u32, container_name, "data", size_mb)
                    .await?;
                if dir_is_empty(&host_path).await? {
                    copy_tree(&src, &host_path).await?;
                    info!(
                        "📦 {}: data at {} carried from the image volume into {}",
                        container_name, dest, host_path
                    );
                } else {
                    warn!(
                        "📦 {}: new volume {} already holds data; the image volume at {} ({}) is left in place",
                        container_name, host_path, dest, src
                    );
                    remove_volumes = false;
                }
            }
        }
        force_remove(&self.runtime_binary, container_name, remove_volumes)
            .await
            .map_err(|e| format!("rm {}: {}", container_name, e))?;
        Ok(())
    }

    /// Build volume mount args
    fn get_volume_mount_args(
        &self,
        host_path: &str,
        container_path: &str,
        read_only: bool,
    ) -> Vec<String> {
        let mount_spec = if read_only {
            format!("{}:{}:ro", host_path, container_path)
        } else {
            format!("{}:{}", host_path, container_path)
        };

        vec!["-v".to_string(), mount_spec]
    }

    /// `os/arch` of a local image (e.g. `linux/arm64`), or None if it can't be read.
    async fn image_platform(&self, image: &str) -> Option<String> {
        let out = tokio::process::Command::new(&self.runtime_binary)
            .args([
                "image",
                "inspect",
                "--format",
                "{{.Os}}/{{.Architecture}}",
                image,
            ])
            .output()
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let platform = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!platform.is_empty()).then_some(platform)
    }

    /// Best-effort explanation for a container that has no IP right after start:
    /// exit code plus the tail of its output.
    async fn describe_start_failure(&self, container_name: &str) -> String {
        let state = tokio::process::Command::new(&self.runtime_binary)
            .args([
                "inspect",
                "--format",
                "{{.State.Status}} {{.State.ExitCode}}",
                container_name,
            ])
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let (status, exit_code) = state.split_once(' ').unwrap_or((state.as_str(), ""));

        if status == "running" {
            return "IPv4 assignment failed (container is running but has no address)".into();
        }

        let logs = tokio::process::Command::new(&self.runtime_binary)
            .args(["logs", "--tail", "20", container_name])
            .output()
            .await
            .map(|o| {
                format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&o.stdout),
                    String::from_utf8_lossy(&o.stderr)
                )
            })
            .unwrap_or_default();

        start_failure_message(exit_code, &logs)
    }

    /// List user's containers
    pub async fn list_user_containers(
        &self,
        owner_pubkey: &str,
    ) -> Result<Vec<ContainerInfo>, Box<dyn std::error::Error + Send + Sync>> {
        debug!("Listing containers for owner: {}", owner_pubkey);

        let output = tokio::process::Command::new(&self.runtime_binary)
            .args([
                "ps",
                "-a",
                "--format",
                "json",
                "--filter",
                &format!("label=owner_pubkey={}", owner_pubkey),
                "--filter",
                "label=managed_by=nordkraft",
            ])
            .output()
            .await?;

        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into());
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let mut containers = Vec::new();

        // Parse NDJSON (one JSON object per line)
        for line in stdout.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }

            let container: serde_json::Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(e) => {
                    warn!("Failed to parse container JSON: {}", e);
                    continue;
                }
            };

            // Skip infra/pause containers
            let image = container["Image"].as_str().unwrap_or("");
            if image.contains("pause") || image.contains("infra") {
                continue;
            }

            // Get container name
            let name = container["Names"].as_str().unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }

            let container_id = container["ID"].as_str().unwrap_or("").to_string();
            let status = container["Status"].as_str().unwrap_or("").to_string();
            let created_at = container["CreatedAt"].as_str().unwrap_or("").to_string();

            // Get ports from labels
            let ports = self.get_ports_from_container(&container);

            // Get IPv4 from macvlan network
            let container_ip = self.macvlan.get_container_ipv4(&name).await.ok().flatten();

            // Get IPv6 - try label first, then fetch live via SLAAC
            let ipv6_address = match self.get_label_value(&container, "ipv6_address") {
                Some(ipv6) => Some(ipv6),
                // Fallback: fetch live from macvlan (SLAAC-assigned)
                None if self.network_mode == NetworkMode::Macvlan => {
                    self.macvlan.get_container_ipv6(&name).await.ok().flatten()
                }
                None => None,
            };

            let ipv6_enabled = self
                .get_label_value(&container, "ipv6_enabled")
                .map(|v| v == "true")
                .unwrap_or(false)
                || ipv6_address.is_some();

            // Build port mappings with proper URLs
            let bridge_host = self.is_bridge().then(|| self.publish_host().to_string());
            let published = self.get_published_ports(&container);
            let port_mappings: Vec<PortMapping> = ports
                .iter()
                .map(|port_spec| {
                    let access_url = if let Some(ref host) = bridge_host {
                        let hp = published
                            .iter()
                            .find(|pp| pp.port == port_spec.port)
                            .map(|pp| pp.host_port)
                            .unwrap_or(port_spec.port);
                        bridge_url(host, hp, &port_spec.protocol)
                    } else if let Some(ref ip) = container_ip {
                        match (port_spec.port, port_spec.protocol.as_str()) {
                            (80, "tcp") => format!("http://{}", ip),
                            (443, "tcp") => format!("https://{}", ip),
                            (p, "tcp") => format!("{}:{}", ip, p),
                            (p, proto) => format!("{}:{}/{}", ip, p, proto),
                        }
                    } else {
                        format!(":{}", port_spec.port)
                    };

                    let ipv6_url = ipv6_address
                        .as_ref()
                        .map(|ipv6| crate::models::build_ipv6_url(ipv6, port_spec.port));

                    PortMapping {
                        port: port_spec.port,
                        protocol: port_spec.protocol.clone(),
                        access_url,
                        ipv6_url,
                    }
                })
                .collect();

            containers.push(ContainerInfo {
                container_id,
                name,
                image: image.to_string(),
                status,
                pod_id: None,
                created_at,
                ports: port_mappings,
                container_ip,
                ipv6_address,
                ipv6_enabled,
                labels: user_labels(container["Labels"].as_str().unwrap_or("")),
                volume: None,
            });
        }

        // Volume size and usage, one lookup for the whole list
        let names: Vec<String> = containers.iter().map(|c| c.name.clone()).collect();
        let mut volumes = self.persistence.volume_infos(&names).await;
        for c in &mut containers {
            c.volume = volumes.remove(&c.name);
        }

        debug!("Found {} containers", containers.len());
        Ok(containers)
    }

    /// Get label value from container JSON
    fn get_label_value(&self, container: &serde_json::Value, key: &str) -> Option<String> {
        let labels_str = container["Labels"].as_str()?;
        let prefix = format!("{}=", key);

        for start_candidate in labels_str.match_indices(&prefix) {
            let start = start_candidate.0;

            // Must be at start of string or after comma
            if start > 0 && labels_str.as_bytes()[start - 1] != b',' {
                continue;
            }

            let value_start = start + prefix.len();
            let rest = &labels_str[value_start..];

            // Walk forward respecting bracket/brace nesting
            let mut depth = 0i32;
            let mut end = rest.len();
            for (i, ch) in rest.char_indices() {
                match ch {
                    '[' | '{' => depth += 1,
                    ']' | '}' => depth -= 1,
                    ',' if depth == 0 => {
                        end = i;
                        break;
                    }
                    _ => {}
                }
            }

            return Some(rest[..end].to_string());
        }

        None
    }

    /// Bridge mode: host↔container port mapping from the app_published label.
    fn get_published_ports(&self, container: &serde_json::Value) -> Vec<PublishedPort> {
        self.get_label_value(container, "app_published")
            .and_then(|s| serde_json::from_str::<Vec<PublishedPort>>(&s).ok())
            .unwrap_or_default()
    }

    /// Bridge mode: host ports already published by any Nordkraft container
    /// on this node (running or stopped — a stopped one keeps its mapping).
    async fn host_ports_in_use(&self) -> std::collections::HashSet<u16> {
        let mut set = std::collections::HashSet::new();
        let output = tokio::process::Command::new(&self.runtime_binary)
            .args([
                "ps",
                "-a",
                "--format",
                "json",
                "--filter",
                "label=managed_by=nordkraft",
            ])
            .output()
            .await;
        let Ok(output) = output else { return set };
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Ok(c) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            for pp in self.get_published_ports(&c) {
                set.insert(pp.host_port);
            }
        }
        set
    }

    /// Bridge mode: URLs a caller can reach a container's published ports on.
    /// Empty in macvlan mode.
    pub async fn access_urls(&self, container_name: &str) -> Vec<String> {
        if !self.is_bridge() {
            return vec![];
        }
        let output = tokio::process::Command::new(&self.runtime_binary)
            .args(["inspect", container_name])
            .output()
            .await;
        let Ok(output) = output else { return vec![] };
        let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
            return vec![];
        };
        let Some(c) = raw.as_array().and_then(|a| a.first()) else {
            return vec![];
        };
        let labels = &c["Config"]["Labels"];
        let published: Vec<PublishedPort> = labels["app_published"]
            .as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let host = self.publish_host();
        published
            .iter()
            .map(|p| bridge_url(host, p.host_port, &p.protocol))
            .collect()
    }

    /// Get ports from container labels — only returns ports if explicitly set via app_ports label.
    /// Base runtime images (node, python, ubuntu etc.) have no label and return empty.
    fn get_ports_from_container(&self, container: &serde_json::Value) -> Vec<PortSpec> {
        if let Some(ports_str) = self.get_label_value(container, "app_ports") {
            if let Ok(ports) = serde_json::from_str::<Vec<PortSpec>>(&ports_str) {
                return ports;
            }
        }
        vec![]
    }

    /// Stop a container
    pub async fn stop_container(
        &self,
        container_id: &str,
        owner_pubkey: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let containers = self.list_user_containers(owner_pubkey).await?;
        if !containers
            .iter()
            .any(|c| c.container_id == container_id || c.name == container_id)
        {
            return Err("Container not found or access denied".into());
        }

        let output = tokio::process::Command::new(&self.runtime_binary)
            .args(["stop", container_id])
            .output()
            .await?;

        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into());
        }

        info!("⏹️ Stopped container: {}", container_id);
        Ok(())
    }

    /// Start a container
    pub async fn start_container(
        &self,
        container_id: &str,
        owner_pubkey: &str,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let containers = self.list_user_containers(owner_pubkey).await?;
        if !containers
            .iter()
            .any(|c| c.container_id == container_id || c.name == container_id)
        {
            return Err("Container not found or access denied".into());
        }

        let output = tokio::process::Command::new(&self.runtime_binary)
            .args(["start", container_id])
            .output()
            .await?;

        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into());
        }

        info!("▶️ Started container: {}", container_id);
        Ok(())
    }

    /// Remove a container
    pub async fn remove_container(
        &self,
        container_id: &str,
        owner_pubkey: &str,
        user_slot: Option<i32>,
        nats: Option<&NatsService>,
        node_id: Option<&str>,
        force: bool,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let containers = self.list_user_containers(owner_pubkey).await?;
        let container = containers
            .iter()
            .find(|c| c.container_id == container_id || c.name == container_id);

        if container.is_none() {
            return Err("Container not found or access denied".into());
        }

        let container_name = container.unwrap().name.clone();

        // Graceful stop first (SIGTERM, then SIGKILL after stop_timeout) —
        // unless forced, in which case `rm -f` kills it straight away.
        if !force {
            let _ = tokio::process::Command::new(&self.runtime_binary)
                .args([
                    "stop",
                    "-t",
                    &self.stop_timeout.to_string(),
                    &container_name,
                ])
                .output()
                .await;
        }

        // Remove container
        force_remove(&self.runtime_binary, &container_name, true).await?;

        // ========== CNI IPAM STATE CLEANUP ==========
        // Clean up CNI host-local IPAM state file to keep DB and CNI in sync
        if let Some(ref ip) = container.unwrap().container_ip {
            // Use the macvlan network name for cleanup
            if let Some(slot) = user_slot {
                let network_name = self.network_name_for_slot(slot);
                let cni_file = format!("/var/lib/cni/networks/{}/{}", network_name, ip);
                match tokio::fs::remove_file(&cni_file).await {
                    Ok(_) => {
                        info!("🧹 Cleaned CNI IPAM state: {} for IP {}", network_name, ip);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        debug!("CNI state file already removed: {}", cni_file);
                    }
                    Err(e) => {
                        warn!(
                            "Failed to clean CNI state file {}: {} (continuing anyway)",
                            cni_file, e
                        );
                    }
                }
            }
        }

        // Clean up volume if it exists
        if let Some(slot) = user_slot {
            let _ = self
                .persistence
                .remove_container_volumes(slot as u32, &container_name)
                .await;
        }

        // Notify controller via NATS
        if let (Some(nats), Some(node)) = (nats, node_id) {
            let msg = NatsMessage::ContainerDeleted {
                container_name: container_name.clone(),
                node_id: node.to_string(),
            };
            let _ = nats
                .publish_message(NatsSubjects::CONTAINER_DELETED.to_string(), &msg)
                .await;
        }

        info!("🗑️ Removed container: {}", container_name);
        Ok(())
    }

    /// Admin tenant purge, node side: force-remove every container this node
    /// runs for `owner_pubkey`, clear their CNI IPAM state, then delete the
    /// tenant's whole data directory (volumes and volume backups).
    ///
    /// Unlike `remove_container` there is no graceful stop and no backup — the
    /// point is that nothing is left. Errs (without touching the data
    /// directory) if any container is still listed afterwards, so the
    /// controller never deletes DB rows for a node that did not converge.
    pub async fn purge_owner(
        &self,
        owner_pubkey: &str,
        user_slot: u32,
    ) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        // An empty or malformed key would widen the label filter below.
        if !crate::services::tenant_purge::is_wireguard_key(owner_pubkey) {
            return Err("refusing to purge: owner key is not a WireGuard public key".into());
        }

        let containers = self.list_user_containers(owner_pubkey).await?;
        let mut removed = Vec::new();

        for c in &containers {
            force_remove(&self.runtime_binary, &c.name, true)
                .await
                .map_err(|e| format!("rm -f {} failed: {}", c.name, e))?;

            if let Some(ip) = &c.container_ip {
                let network_name = self.network_name_for_slot(user_slot as i32);
                let cni_file = format!("/var/lib/cni/networks/{}/{}", network_name, ip);
                match tokio::fs::remove_file(&cni_file).await {
                    Ok(_) => debug!("🧹 Cleaned CNI IPAM state {}", cni_file),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => warn!("Failed to clean CNI state {}: {}", cni_file, e),
                }
            }

            info!("🗑️ Purged container {} (slot {})", c.name, user_slot);
            removed.push(c.name.clone());
        }

        let left = self.list_user_containers(owner_pubkey).await?;
        if !left.is_empty() {
            let names: Vec<&str> = left.iter().map(|c| c.name.as_str()).collect();
            return Err(
                format!("containers still present after purge: {}", names.join(", ")).into(),
            );
        }

        self.persistence.remove_tenant_data(user_slot).await?;
        Ok(removed)
    }

    /// Get container logs
    pub async fn get_container_logs(
        &self,
        container_id: &str,
        owner_pubkey: &str,
        lines: Option<usize>,
    ) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let containers = self.list_user_containers(owner_pubkey).await?;
        if !containers
            .iter()
            .any(|c| c.container_id == container_id || c.name == container_id)
        {
            return Err("Container not found or access denied".into());
        }

        let mut args = vec!["logs".to_string()];
        if let Some(n) = lines {
            args.extend_from_slice(&["--tail".to_string(), n.to_string()]);
        }
        args.push(container_id.to_string());

        let output = tokio::process::Command::new(&self.runtime_binary)
            .args(&args)
            .output()
            .await?;

        // Combine stdout and stderr (logs can be in either)
        let mut logs = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if !stderr.is_empty() && !stderr.contains("Error") {
            logs.push_str(&stderr);
        }

        Ok(logs)
    }

    /// Read cpu and memory limits from `nerdctl inspect --mode=native`, whose OCI
    /// runtime spec carries the limits the runtime actually enforces:
    ///
    ///   Spec.linux.resources.memory.limit          → bytes
    ///   Spec.linux.resources.cpu.quota / .period   → cores
    ///
    /// Returns (cpu_cores, memory_bytes); either may be None. Best effort by design:
    /// a limit we cannot read stays None so callers can say "unknown" instead of
    /// inventing a value.
    async fn inspect_native_limits(&self, container_id: &str) -> (Option<f64>, Option<i64>) {
        let output = match tokio::process::Command::new(&self.runtime_binary)
            .args(["inspect", "--mode=native", container_id])
            .output()
            .await
        {
            Ok(o) if o.status.success() => o,
            Ok(o) => {
                warn!(
                    "native inspect failed for {}: {}",
                    container_id,
                    String::from_utf8_lossy(&o.stderr).trim()
                );
                return (None, None);
            }
            Err(e) => {
                warn!("could not run native inspect for {}: {}", container_id, e);
                return (None, None);
            }
        };

        let raw: serde_json::Value = match serde_json::from_slice(&output.stdout) {
            Ok(v) => v,
            Err(e) => {
                warn!("unparseable native inspect for {}: {}", container_id, e);
                return (None, None);
            }
        };

        let null = serde_json::Value::Null;
        let first = raw.as_array().and_then(|arr| arr.first()).unwrap_or(&null);
        let resources = &first["Spec"]["linux"]["resources"];

        let memory = resources["memory"]["limit"].as_i64().filter(|&m| m > 0);

        let cpu = match (
            resources["cpu"]["quota"].as_i64(),
            resources["cpu"]["period"].as_i64(),
        ) {
            (Some(quota), Some(period)) if quota > 0 && period > 0 => {
                Some(quota as f64 / period as f64)
            }
            _ => None,
        };

        (cpu, memory)
    }

    /// Inspect a single container — calls `nerdctl inspect` and extracts rich data.
    /// Only succeeds if the container is owned by owner_pubkey (label check).
    /// Bind mounts (host source, container destination) and whether the
    /// container is running, straight from the runtime. No owner check: the
    /// caller resolves ownership first.
    pub async fn inspect_mounts_and_state(
        &self,
        container_id: &str,
    ) -> Result<(Vec<(String, String)>, bool), Box<dyn std::error::Error + Send + Sync>> {
        let output = tokio::process::Command::new(&self.runtime_binary)
            .args(["inspect", container_id])
            .output()
            .await?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
        }
        let raw: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        let c = raw
            .as_array()
            .and_then(|arr| arr.first())
            .ok_or("Empty inspect output")?;
        let mounts = c["Mounts"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter(|m| m["Type"].as_str().unwrap_or("bind") == "bind")
                    .filter_map(|m| {
                        Some((
                            m["Source"].as_str()?.to_string(),
                            m["Destination"].as_str()?.to_string(),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let running = c["State"]["Running"].as_bool().unwrap_or(false);
        Ok((mounts, running))
    }

    pub async fn inspect_container(
        &self,
        container_id: &str,
        owner_pubkey: &str,
        node_id: &str,
    ) -> Result<
        crate::services::nats_service::ContainerInspectData,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        // Ownership check via list first
        let owned = self
            .list_user_containers(owner_pubkey)
            .await?
            .into_iter()
            .find(|c| c.container_id == container_id || c.name == container_id)
            .ok_or("Container not found or access denied")?;

        // Run nerdctl inspect for rich data
        let output = tokio::process::Command::new(&self.runtime_binary)
            .args(["inspect", container_id])
            .output()
            .await?;

        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
        }

        let raw: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        // nerdctl inspect returns an array — take first element
        let c = raw
            .as_array()
            .and_then(|arr| arr.first())
            .ok_or("Empty inspect output")?;

        let state = &c["State"];
        let config = &c["Config"];
        let host_config = &c["HostConfig"];

        // Runtime: the label written at deploy. nerdctl doesn't expose the
        // runtime in HostConfig like Docker does, so containers from before
        // the label existed fall back to the tap0_kata interface Kata creates.
        let runtime = match config["Labels"][RUNTIME_LABEL].as_str() {
            Some(labelled) => labelled.to_string(),
            None => {
                let networks = &c["NetworkSettings"]["Networks"];
                let is_kata = networks
                    .as_object()
                    .map(|nets| nets.keys().any(|k| k.contains("kata")))
                    .unwrap_or(false);
                if is_kata {
                    "kata".to_string()
                } else {
                    "runc".to_string()
                }
            }
        };

        // CPU limit: NanoCPUs → cores
        let cpu_limit = host_config["NanoCpus"].as_i64().map(|n| n as f64 / 1e9);

        // Memory limit in bytes (0 = unlimited)
        let memory_limit = host_config["Memory"].as_i64().filter(|&m| m > 0);

        // nerdctl's dockercompat inspect omits HostConfig entirely on some builds
        // (observed with containerd + Kata), so NanoCpus/Memory read as null even
        // though cgroup limits are enforced and `nerdctl stats` reports them. Fall
        // back to the native view, whose OCI spec carries what the runtime applies.
        // Without this the CLI receives null and substitutes 0.5 cpu / 512m, which
        // silently writes wrong limits into every generated .nk spec.
        let (cpu_limit, memory_limit) = if cpu_limit.is_none() || memory_limit.is_none() {
            let (native_cpu, native_memory) = self.inspect_native_limits(container_id).await;
            (cpu_limit.or(native_cpu), memory_limit.or(native_memory))
        } else {
            (cpu_limit, memory_limit)
        };

        // Environment variables
        let env_vars: Vec<String> = config["Env"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();

        // Entrypoint + Cmd combined as effective command
        let mut command: Vec<String> = config["Entrypoint"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        let cmd_part: Vec<String> = config["Cmd"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        command.extend(cmd_part);

        // Mounts (volumes)
        let volume_mounts: Vec<String> = c["Mounts"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        let src = m["Source"].as_str()?;
                        let dst = m["Destination"].as_str()?;
                        Some(format!("{}:{}", src, dst))
                    })
                    .collect()
            })
            .unwrap_or_default();

        // Only a bind mount is a managed volume. tmpfs mounts and the anonymous
        // volumes the runtime makes for image VOLUMEs are not persistence — and
        // used to make every container report it.
        let persistence_enabled = c["Mounts"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|m| m["Type"] == "bind"));

        // Labels as HashMap
        let labels: std::collections::HashMap<String, String> = config["Labels"]
            .as_object()
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                    .collect()
            })
            .unwrap_or_default();

        // Volume size/usage from the quota sidecar; mount path from the runtime
        let volume = self
            .persistence
            .volume_infos(std::slice::from_ref(&owned.name))
            .await
            .remove(&owned.name)
            .map(|mut v| {
                let marker = format!("/volumes/{}/", owned.name);
                v.mount_path = volume_mounts.iter().find_map(|m| {
                    let (src, dst) = m.split_once(':')?;
                    src.contains(&marker).then(|| dst.to_string())
                });
                v
            });

        Ok(crate::services::nats_service::ContainerInspectData {
            container_id: c["Id"].as_str().unwrap_or(container_id).to_string(),
            name: owned.name.clone(),
            image: owned.image.clone(),
            image_digest: None, // nerdctl inspect doesn't expose digest directly
            status: state["Status"]
                .as_str()
                .unwrap_or(&owned.status)
                .to_string(),
            created_at: c["Created"]
                .as_str()
                .unwrap_or(&owned.created_at)
                .to_string(),
            started_at: state["StartedAt"].as_str().map(String::from),
            finished_at: state["FinishedAt"]
                .as_str()
                .filter(|s| !s.is_empty() && *s != "0001-01-01T00:00:00Z")
                .map(String::from),
            exit_code: state["ExitCode"].as_i64(),
            restart_count: labels
                .get("containerd.io/restart.count")
                .and_then(|v| v.parse::<i64>().ok()),
            container_ip: owned.container_ip,
            ipv6_address: owned.ipv6_address,
            ipv6_enabled: owned.ipv6_enabled,
            ports: owned
                .ports
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "port": p.port,
                        "protocol": p.protocol,
                        "access_url": p.access_url,
                        "ipv6_url": p.ipv6_url
                    })
                })
                .collect(),
            env_vars,
            command,
            hostname: config["Hostname"].as_str().map(String::from),
            node_id: node_id.to_string(),
            runtime,
            cpu_limit,
            memory_limit,
            persistence_enabled,
            volume_mounts,
            volume,
            labels,
        })
    }
}

// ============= KATA VOLUME VALIDATION =============

/// Check if virtiofsd binary exists
pub fn find_virtiofsd() -> Option<String> {
    let paths = [
        "/usr/libexec/virtiofsd",
        "/usr/lib/qemu/virtiofsd",
        "/usr/local/bin/virtiofsd",
        "/usr/bin/virtiofsd",
        "/opt/kata/libexec/virtiofsd",
    ];

    for path in paths {
        if std::path::Path::new(path).exists() {
            return Some(path.to_string());
        }
    }

    if let Ok(output) = std::process::Command::new("which")
        .arg("virtiofsd")
        .output()
    {
        if output.status.success() {
            return Some(String::from_utf8_lossy(&output.stdout).trim().to_string());
        }
    }

    None
}

/// Find Kata configuration file
pub fn find_kata_config() -> Option<String> {
    let configs = [
        "/opt/kata/share/defaults/kata-containers/configuration.toml",
        "/etc/kata-containers/configuration.toml",
        "/usr/share/kata-containers/defaults/configuration.toml",
        "/usr/share/defaults/kata-containers/configuration.toml",
    ];

    for path in configs {
        if std::path::Path::new(path).exists() {
            return Some(path.to_string());
        }
    }
    None
}

/// Check if Kata is configured for virtio-fs
pub fn check_kata_virtiofs_config() -> (bool, Option<String>, Option<String>) {
    let config_path = match find_kata_config() {
        Some(p) => p,
        None => return (false, None, None),
    };

    let content = match std::fs::read_to_string(&config_path) {
        Ok(c) => c,
        Err(_) => return (false, None, None),
    };

    let mut shared_fs: Option<String> = None;
    let mut virtio_fs_daemon: Option<String> = None;

    for line in content.lines() {
        let line = line.trim();

        if line.starts_with("shared_fs") {
            if let Some(value) = line.split('=').nth(1) {
                let value = value.trim().trim_matches('"').trim_matches('\'');
                shared_fs = Some(value.to_string());
            }
        }

        if line.starts_with("virtio_fs_daemon") {
            if let Some(value) = line.split('=').nth(1) {
                let value = value.trim().trim_matches('"').trim_matches('\'');
                virtio_fs_daemon = Some(value.to_string());
            }
        }
    }

    let is_virtiofs = shared_fs.as_deref() == Some("virtio-fs");
    let daemon_exists = virtio_fs_daemon
        .as_ref()
        .map(|p| std::path::Path::new(p).exists())
        .unwrap_or(false);

    (is_virtiofs && daemon_exists, shared_fs, virtio_fs_daemon)
}

/// Validate Kata volume support
pub fn validate_kata_volume_support() -> (bool, Vec<String>) {
    let mut issues = Vec::new();

    let virtiofsd_path = find_virtiofsd();
    if virtiofsd_path.is_none() {
        issues.push(
            "❌ virtiofsd NOT FOUND - Kata volumes will be EMPTY!\n   \
             Install: sudo apt install qemu-system-x86  (or)  sudo apt install virtiofsd"
                .to_string(),
        );
    } else {
        debug!("virtiofsd binary: {:?}", virtiofsd_path.as_ref());
    }

    let kata_config = find_kata_config();
    if kata_config.is_none() {
        issues.push(
            "❌ Kata configuration.toml NOT FOUND - is kata-containers installed?".to_string(),
        );
    } else {
        debug!("Kata config: {:?}", kata_config.as_ref());
    }

    let (virtiofs_configured, shared_fs, daemon_path) = check_kata_virtiofs_config();

    match shared_fs.as_deref() {
        Some("virtio-fs") => {
            debug!("Kata shared_fs = virtio-fs");
        }
        Some("virtio-9p") => {
            issues.push(
                "⚠️ Kata using virtio-9p (SLOW!) - recommend changing to virtio-fs".to_string(),
            );
        }
        Some(other) => {
            issues.push(format!(
                "❌ Kata shared_fs = '{}' - must be 'virtio-fs' for volume support",
                other
            ));
        }
        None => {
            issues.push("❌ Could not determine Kata shared_fs setting".to_string());
        }
    }

    if let Some(daemon) = daemon_path {
        if std::path::Path::new(&daemon).exists() {
            debug!("Kata virtio_fs_daemon: {}", daemon);
        } else {
            issues.push(format!(
                "❌ Kata virtio_fs_daemon path '{}' does not exist!",
                daemon
            ));
        }
    }

    let containerd_config = "/etc/containerd/config.toml";
    if std::path::Path::new(containerd_config).exists() {
        if let Ok(content) = std::fs::read_to_string(containerd_config) {
            if content.contains("kata") || content.contains("io.containerd.kata") {
                debug!("containerd config references Kata");
            } else {
                issues.push(
                    "⚠️ containerd config.toml doesn't mention Kata - may not be registered"
                        .to_string(),
                );
            }
        }
    } else {
        issues.push(format!(
            "❌ {} not found - containerd not configured",
            containerd_config
        ));
    }

    let can_use_volumes = virtiofs_configured && virtiofsd_path.is_some();
    (can_use_volumes, issues)
}

/// Log Kata setup status
pub fn log_kata_setup_status() {
    info!("🔍 Validating Kata Containers setup...");

    let (volumes_ok, issues) = validate_kata_volume_support();

    if volumes_ok && issues.is_empty() {
        info!("✅ Kata Containers fully validated - VM isolation with virtio-fs volumes ready");
    } else if volumes_ok {
        warn!("⚠️ Kata Containers has warnings:");
        for issue in &issues {
            warn!("   {}", issue);
        }
        info!("   Volumes should still work, but check warnings above");
    } else {
        error!("❌ Kata Containers volume support NOT READY:");
        for issue in &issues {
            error!("   {}", issue);
        }
        error!("   Deployments with persistence=true will have EMPTY volumes!");
        error!("   Fix the issues above, or choose another runtime with RUNTIME=");
    }
}

/// The `user.*` labels from a nerdctl `ps` label string ("a=b,c=d"), prefix
/// stripped. Values may contain '=' but not ','.
pub fn user_labels(labels: &str) -> HashMap<String, String> {
    labels
        .split(',')
        .filter_map(|kv| kv.split_once('='))
        .filter_map(|(k, v)| {
            k.strip_prefix("user.")
                .map(|k| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// Lifecycle + user labels as nerdctl label pairs.
///   nordkraft.auto_stop / nordkraft.auto_delete / nordkraft.max_lifetime — seconds
///   nordkraft.restart — the spec word (what was asked for; nerdctl holds the policy)
///   user.<key> — free-form labels, kept out of Nordkraft's own namespace
pub fn sandbox_labels(sandbox: &SandboxSpec) -> Vec<(String, String)> {
    use crate::models::parse_duration_secs;
    let mut out = Vec::new();
    let lc = &sandbox.lifecycle;
    if let Some(r) = &lc.restart {
        out.push(("nordkraft.restart".into(), r.clone()));
    }
    for (name, value) in [
        ("auto_stop", &lc.auto_stop),
        ("auto_delete", &lc.auto_delete),
        ("max_lifetime", &lc.max_lifetime),
    ] {
        if let Some(secs) = value.as_deref().and_then(parse_duration_secs) {
            out.push((format!("nordkraft.{name}"), secs.to_string()));
        }
    }
    let mut keys: Vec<_> = sandbox.labels.keys().collect();
    keys.sort();
    for k in keys {
        out.push((format!("user.{k}"), sandbox.labels[k].clone()));
    }
    out
}

#[cfg(test)]
mod sandbox_label_tests {
    use super::*;

    #[test]
    fn labels_are_seconds_and_namespaced() {
        let mut sb = SandboxSpec::default();
        sb.lifecycle.auto_stop = Some("15m".into());
        sb.lifecycle.max_lifetime = Some("0".into());
        sb.lifecycle.restart = Some("never".into());
        sb.labels.insert("workspace".into(), "ws-1".into());
        let got = sandbox_labels(&sb);
        assert!(got.contains(&("nordkraft.auto_stop".into(), "900".into())));
        assert!(got.contains(&("nordkraft.max_lifetime".into(), "0".into())));
        assert!(got.contains(&("nordkraft.restart".into(), "never".into())));
        assert!(got.contains(&("user.workspace".into(), "ws-1".into())));
        assert!(!got.iter().any(|(k, _)| k == "nordkraft.auto_delete"));
    }

    #[test]
    fn user_labels_from_ps_string() {
        let got =
            user_labels("managed_by=nordkraft,user.workspace=ws-1,user.tier=a=b,owner_pubkey=k");
        assert_eq!(got.len(), 2);
        assert_eq!(got["workspace"], "ws-1");
        assert_eq!(got["tier"], "a=b");
    }
}

#[cfg(test)]
mod start_failure_tests {
    use super::*;

    #[test]
    fn arm64_image_on_amd64_node_is_rejected() {
        let msg = arch_mismatch_message("linux/arm64", "amd64").unwrap();
        assert!(msg.contains("image is linux/arm64"));
        assert!(msg.contains("this node is linux/amd64"));
        assert!(msg.contains("--platform linux/amd64"));
    }

    #[test]
    fn matching_or_unknown_arch_passes() {
        assert!(arch_mismatch_message("linux/amd64", "amd64").is_none());
        assert!(arch_mismatch_message("linux/arm64", "arm64").is_none());
        assert!(arch_mismatch_message("", "amd64").is_none());
        assert!(arch_mismatch_message("linux/unknown", "amd64").is_none());
    }

    #[test]
    fn rust_arch_maps_to_oci() {
        assert_eq!(oci_arch("x86_64"), "amd64");
        assert_eq!(oci_arch("aarch64"), "arm64");
        assert_eq!(oci_arch("riscv64"), "riscv64");
    }

    #[test]
    fn start_failure_keeps_last_three_lines() {
        let logs = "boot\n\nline a\nline b\nfatal: config invalid\n";
        assert_eq!(
            start_failure_message("1", logs),
            "Container exited right after start (exit code 1): line a | line b | fatal: config invalid"
        );
    }

    #[test]
    fn start_failure_without_output() {
        assert_eq!(
            start_failure_message("", "\n \n"),
            "Container exited right after start with no output"
        );
    }
}

#[cfg(test)]
mod image_volume_tests {
    use super::*;

    fn mounts() -> Vec<MountPoint> {
        serde_json::from_str(
            r#"[{"Type":"tmpfs","Source":"tmpfs","Destination":"/tmp","Mode":"rw","RW":true,"Propagation":""},
                {"Type":"volume","Name":"3465dc","Source":"/var/lib/nerdctl/1935db59/volumes/default/3465dc/_data","Destination":"/data","Mode":"","RW":true,"Propagation":""},
                {"Type":"bind","Source":"/var/lib/nordkraft/users/1/volumes/app-x/data","Destination":"/rails/storage","Mode":"","RW":true,"Propagation":""}]"#,
        )
        .unwrap()
    }

    #[test]
    fn anonymous_volume_is_found_by_destination() {
        let m = mounts();
        assert_eq!(
            anonymous_volume_source(&m, "/data/").as_deref(),
            Some("/var/lib/nerdctl/1935db59/volumes/default/3465dc/_data")
        );
        // a bind mount is the managed volume, not an image volume
        assert_eq!(anonymous_volume_source(&m, "/rails/storage"), None);
        assert_eq!(anonymous_volume_source(&m, "/tmp"), None);
        assert_eq!(anonymous_volume_source(&[], "/data"), None);
    }

    #[test]
    fn null_mounts_parse_to_nothing() {
        let m: Option<Vec<MountPoint>> = serde_json::from_str("null").unwrap();
        assert!(m.is_none());
    }

    #[test]
    fn paths_compare_without_trailing_slash() {
        assert_eq!(norm_path("/data/"), "/data");
        assert_eq!(norm_path("/data"), "/data");
        assert_eq!(norm_path("/"), "/");
        assert_eq!(
            norm_path(" /var/lib/postgresql/data "),
            "/var/lib/postgresql/data"
        );
    }

    #[test]
    fn runtime_error_is_one_line() {
        let stderr = "\x1b[2Kpulling...\ntime=\"x\" level=fatal msg=\"failed to resolve image: not found\"\n";
        assert_eq!(
            clean_runtime_error(stderr),
            "failed to resolve image: not found"
        );
        assert_eq!(clean_runtime_error("  \nsomething odd\n"), "something odd");
        assert_eq!(clean_runtime_error(""), "Unknown error");
    }
}

#[cfg(test)]
mod runtime_arg_tests {
    use super::*;

    #[test]
    fn kata_is_selected_by_its_runtime_class() {
        assert_eq!(
            runtime_args(
                Runtime::Kata,
                "io.containerd.kata.v2",
                "/usr/local/bin/runsc"
            ),
            ["--runtime", "io.containerd.kata.v2"]
        );
    }

    #[test]
    fn gvisor_is_selected_by_the_path_to_runsc_not_by_its_shim() {
        let args = runtime_args(
            Runtime::Gvisor,
            "io.containerd.kata.v2",
            "/opt/gvisor/runsc",
        );
        assert_eq!(args, ["--runtime", "/opt/gvisor/runsc"]);
        assert!(!args.iter().any(|a| a.contains("io.containerd.runsc")));
    }

    #[test]
    fn runc_adds_nothing() {
        assert!(runtime_args(
            Runtime::Runc,
            "io.containerd.kata.v2",
            "/usr/local/bin/runsc"
        )
        .is_empty());
    }
}

#[cfg(test)]
mod resolver_tests {
    use super::*;

    #[test]
    fn sandboxes_resolve_through_egress_when_there_is_one() {
        assert_eq!(sandbox_resolvers(Some("10.0.2.40")), ["10.0.2.40"]);
        assert_eq!(sandbox_resolvers(None), ["8.8.8.8", "8.8.4.4"]);
    }
}
