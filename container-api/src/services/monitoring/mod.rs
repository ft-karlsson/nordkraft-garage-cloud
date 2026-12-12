//! Monitoring Foundation: what every node and container is doing, and who
//! gets told. See setup/MONITORING.md.
//!
//! Agent side ([`sampler`]): every heartbeat, a scan of containerd for the
//! state of each container, kept as a snapshot the heartbeat carries;
//! every minute, task metrics plus the container's own `/proc/<pid>/net/dev`
//! counters, published as one [`TelemetrySample`] per node on
//! [`SUBJECT_TELEMETRY`]. [`host`] reads the node's own numbers from procfs.
//!
//! Controller side ([`ingest`], [`store`], [`alarms`]): the subscriber
//! writes minute rows, diffs state snapshots into `container_state_changes`,
//! rolls up hourly and prunes; the evaluator opens and closes alarms and
//! pushes each transition to the owner through the signup backend's notify
//! route, the way account deletion and edge health already do.
//!
//! Same shape as the energy pipeline: core NATS, one subscriber, the same
//! Postgres, minutes for 7 days and hours forever. The state snapshot is
//! level-based, so a lost message costs nothing and there is no JetStream.

pub mod alarms;
pub mod host;
pub mod ingest;
pub mod sampler;
pub mod store;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// Agents publish here: one [`TelemetrySample`] per node per interval.
pub const SUBJECT_TELEMETRY: &str = "nordkraft.telemetry.node";

/// What one container used over the interval, as the agent read it.
/// Counters are deltas over the interval; gauges are the value at its end.
/// A container with no live task has its `state` and `None` everywhere else.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContainerSample {
    /// containerd id.
    pub container_id: String,
    /// nerdctl name, what the controller's `containers` table calls it.
    pub name: String,
    /// `running`, `stopped`, `created`, `paused`.
    pub state: String,
    /// Guest cgroup CPU time in the interval, microseconds.
    pub cpu_usec: Option<u64>,
    /// Guest cgroup memory in use and its limit, bytes.
    pub mem_bytes: Option<u64>,
    pub mem_limit_bytes: Option<u64>,
    /// Processes in the container.
    pub pids: Option<u64>,
    /// Bytes through the container's own interface in the interval. On a
    /// bridge-mode macvlan `rx` includes LAN broadcast; `tx` is clean.
    pub rx_bytes: Option<u64>,
    pub tx_bytes: Option<u64>,
    /// The sandbox on the host (VM RAM, guest kernel, VMM, virtiofsd): what
    /// the node spends on this container.
    pub host_mem_bytes: Option<u64>,
    pub host_cpu_usec: Option<u64>,
}

/// Everything one node's containers did over one interval.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySample {
    pub node_id: String,
    /// End of the interval.
    pub ts: DateTime<Utc>,
    pub interval_s: f64,
    pub containers: Vec<ContainerSample>,
}

/// One container's state as the agent sees it, carried by every heartbeat.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContainerState {
    pub container_id: String,
    pub name: String,
    /// `running`, `stopped`, `created`, `paused`.
    pub state: String,
    /// The task's pid when it has one (for Kata, the VMM).
    pub pid: Option<u32>,
    /// Exit status of the last task, when containerd still has it.
    pub exit_code: Option<i64>,
    /// How many times the agent saw the task pid change since it started:
    /// containerd's restart plugin brings a crashed task back with a new pid.
    pub restarts: u32,
    /// Carries a `nordkraft.auto_stop` or `nordkraft.max_lifetime` label, so
    /// the reaper may stop it and a stop is not an alarm.
    pub auto_managed: bool,
}

/// What containerd's task status means to us.
pub fn state_name(status: i32) -> &'static str {
    // containerd.v1.types.Status: UNKNOWN 0, CREATED 1, RUNNING 2, STOPPED 3,
    // PAUSED 4, PAUSING 5.
    match status {
        1 => "created",
        2 => "running",
        3 => "stopped",
        4 | 5 => "paused",
        _ => "stopped",
    }
}

/// Agent side, every heartbeat: the node's own numbers from procfs and the
/// latest container state snapshot, added to the heartbeat's metrics. Cheap
/// (four file reads and a clone), so it runs whether or not the sampler does.
/// The node's runtime and network mode, set once at start on nodes that run
/// containers. Every heartbeat carries them, so the controller can show per
/// node what actually isolates the containers there.
static ISOLATION: std::sync::OnceLock<(&'static str, &'static str)> = std::sync::OnceLock::new();

pub fn set_isolation(runtime: &'static str, network_mode: &'static str) {
    let _ = ISOLATION.set((runtime, network_mode));
}

pub fn fill_heartbeat(m: &mut crate::services::nats_service::NodeMetrics, uplink_iface: &str) {
    if let Some((runtime, network_mode)) = ISOLATION.get() {
        m.runtime = Some(runtime.to_string());
        m.network_mode = Some(network_mode.to_string());
    }
    if let Some((a, b, c)) = host::loadavg() {
        m.load_1 = Some(a);
        m.load_5 = Some(b);
        m.load_15 = Some(c);
    }
    if let Some((total, avail)) = host::meminfo_mb() {
        m.mem_total_mb = Some(total);
        m.mem_available_mb = Some(avail);
    }
    if let Some((rx, tx)) = host::uplink_bytes(uplink_iface) {
        m.uplink_rx_bytes = Some(rx);
        m.uplink_tx_bytes = Some(tx);
    }
    m.agent_version = Some(env!("CARGO_PKG_VERSION").to_string());
    let (containers, ok) = sampler::heartbeat_state();
    m.containers = containers;
    m.containerd_ok = ok;
    if let Some(c) = &m.containers {
        m.container_count = c.iter().filter(|s| s.state == "running").count() as u32;
    }
}

/// Controller: hourly rollup and pruning of the minute tables, every `every`.
/// Idempotent, so a missed run just means the next one does more.
pub fn spawn_rollup(pool: sqlx::PgPool, every: std::time::Duration) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            match store::rollup_and_prune(&pool).await {
                Ok((hours, pruned)) if pruned > 0 => {
                    tracing::info!(
                        "📈 Monitoring rollup: {hours} hour rows, {pruned} minute rows pruned"
                    )
                }
                Ok((hours, _)) => tracing::debug!("Monitoring rollup: {hours} hour rows"),
                Err(e) => tracing::warn!("Monitoring rollup failed: {e}"),
            }
        }
    });
}

/// A counter that went backwards (task restart, interface recreated) counts
/// its current value as the interval's usage, like the energy sampler does.
pub fn delta(now: u64, before: Option<u64>) -> u64 {
    match before {
        Some(b) if now >= b => now - b,
        _ => now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas_tolerate_restarts() {
        assert_eq!(delta(150, Some(100)), 50);
        assert_eq!(delta(30, Some(100)), 30);
        assert_eq!(delta(30, None), 30);
    }

    #[test]
    fn task_status_maps_to_our_states() {
        assert_eq!(state_name(2), "running");
        assert_eq!(state_name(3), "stopped");
        assert_eq!(state_name(1), "created");
        assert_eq!(state_name(4), "paused");
        assert_eq!(state_name(0), "stopped");
    }

    #[test]
    fn wire_format_is_stable() {
        let s = TelemetrySample {
            node_id: "n".into(),
            ts: DateTime::parse_from_rfc3339("2026-12-08T21:00:00Z")
                .unwrap()
                .with_timezone(&Utc),
            interval_s: 60.0,
            containers: vec![ContainerSample {
                container_id: "c".into(),
                name: "app-1".into(),
                state: "running".into(),
                cpu_usec: Some(1),
                mem_bytes: Some(2),
                mem_limit_bytes: Some(3),
                pids: Some(4),
                rx_bytes: Some(5),
                tx_bytes: Some(6),
                host_mem_bytes: None,
                host_cpu_usec: None,
            }],
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"node_id\":\"n\""));
        assert!(json.contains("\"tx_bytes\":6"));
        let back: TelemetrySample = serde_json::from_str(&json).unwrap();
        assert_eq!(back.containers, s.containers);
    }
}
