// src/services/node_capacity.rs — what a node knows about its disks, and
// whether a deploy fits on it.
//
// The agent measures two filesystems with each heartbeat: the one holding the
// volumes (/var/lib/nordkraft, XFS with project quotas) and the one holding
// the containers' own writable layers (/var/lib/containerd, erofs block files
// of a fixed size per container). The controller keeps the latest report per
// node in memory and asks `why_not_fit` before it places a container or lets a
// volume grow. Quotas cap each volume and each rootfs, so the honest measure
// for volumes is what is *allocated*, not what is used today: a node is full
// when the sum of its volume sizes reaches the usable part of the disk.

use crate::services::nats_service::NodeMetrics;
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::path::Path;

/// Filesystem that holds the volumes.
pub const VOLUMES_PATH: &str = "/var/lib/nordkraft";
/// Filesystem that holds container root filesystems (containerd snapshots).
pub const ROOTFS_PATH: &str = "/var/lib/containerd";

const MB: u64 = 1024 * 1024;

/// (total, available) in MB of the filesystem holding `path`, as a
/// non-root user would see it. None when the path does not exist.
pub fn fs_mb(path: &str) -> Option<(u64, u64)> {
    let st = nix::sys::statvfs::statvfs(Path::new(path)).ok()?;
    let frag = st.fragment_size() as u64;
    Some((
        st.blocks() as u64 * frag / MB,
        st.blocks_available() as u64 * frag / MB,
    ))
}

/// Measure the node for a heartbeat. Missing filesystems report None, so a
/// node that has no volumes directory yet simply reports nothing for it.
pub fn collect() -> NodeMetrics {
    let volumes = fs_mb(VOLUMES_PATH);
    let rootfs = fs_mb(ROOTFS_PATH);
    let disk_usage = match volumes {
        Some((total, free)) if total > 0 => (total - free) as f64 * 100.0 / total as f64,
        _ => 0.0,
    };
    NodeMetrics {
        cpu_usage: 0.0,
        memory_usage: 0.0,
        container_count: 0,
        disk_usage,
        disk_total_mb: volumes.map(|v| v.0),
        disk_free_mb: volumes.map(|v| v.1),
        rootfs_total_mb: rootfs.map(|r| r.0),
        rootfs_free_mb: rootfs.map(|r| r.1),
        load_1: None,
        load_5: None,
        load_15: None,
        mem_total_mb: None,
        mem_available_mb: None,
        uplink_rx_bytes: None,
        uplink_tx_bytes: None,
        agent_version: None,
        runtime: None,
        network_mode: None,
        containerd_ok: None,
        containers: None,
    }
}

/// The latest disk report of one node, as the controller keeps it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct NodeCapacity {
    pub disk_total_mb: Option<u64>,
    pub disk_free_mb: Option<u64>,
    pub rootfs_total_mb: Option<u64>,
    pub rootfs_free_mb: Option<u64>,
    pub reported_at: DateTime<Utc>,
}

impl NodeCapacity {
    pub fn from_metrics(m: &NodeMetrics, at: DateTime<Utc>) -> Self {
        Self {
            disk_total_mb: m.disk_total_mb,
            disk_free_mb: m.disk_free_mb,
            rootfs_total_mb: m.rootfs_total_mb,
            rootfs_free_mb: m.rootfs_free_mb,
            reported_at: at,
        }
    }
}

/// What a container needs from a node's disks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Need {
    /// Volume size in MB; 0 when the container has no volume.
    pub volume_mb: u64,
    /// What the container's own filesystem may grow to (the node's erofs
    /// `default_size`), in MB.
    pub rootfs_mb: u64,
}

/// How much of each disk is never handed out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub reserve_percent: u64,
}

/// Why `need` does not fit on a node that already has `allocated_volume_mb`
/// of volumes, or None when it does. A node that has reported nothing
/// (`cap` None, or a field None) is not refused on that count: an older
/// agent must not block deploys, and the caller logs it.
pub fn why_not_fit(
    cap: Option<&NodeCapacity>,
    allocated_volume_mb: u64,
    need: &Need,
    policy: &Policy,
) -> Option<String> {
    let cap = cap?;
    let mut reasons = Vec::new();
    if need.volume_mb > 0 {
        if let Some(total) = cap.disk_total_mb {
            let usable = total.saturating_mul(100 - policy.reserve_percent.min(99)) / 100;
            if allocated_volume_mb + need.volume_mb > usable {
                reasons.push(format!(
                    "volumes: {} MB already allocated + {} MB requested > {} MB usable of {} MB",
                    allocated_volume_mb, need.volume_mb, usable, total
                ));
            }
        }
        if let Some(free) = cap.disk_free_mb {
            if free < need.volume_mb {
                reasons.push(format!(
                    "volumes: {} MB free, {} MB requested",
                    free, need.volume_mb
                ));
            }
        }
    }
    if let (Some(free), Some(total)) = (cap.rootfs_free_mb, cap.rootfs_total_mb) {
        let reserve = total.saturating_mul(policy.reserve_percent.min(99)) / 100;
        if free < need.rootfs_mb.saturating_add(reserve) {
            reasons.push(format!(
                "rootfs: {} MB free, {} MB needed plus {} MB reserve",
                free, need.rootfs_mb, reserve
            ));
        }
    }
    if reasons.is_empty() {
        None
    } else {
        Some(reasons.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cap(disk: (u64, u64), rootfs: (u64, u64)) -> NodeCapacity {
        NodeCapacity {
            disk_total_mb: Some(disk.0),
            disk_free_mb: Some(disk.1),
            rootfs_total_mb: Some(rootfs.0),
            rootfs_free_mb: Some(rootfs.1),
            reported_at: Utc::now(),
        }
    }
    const POLICY: Policy = Policy {
        reserve_percent: 10,
    };

    #[test]
    fn root_filesystem_reports_sizes() {
        let (total, free) = fs_mb("/").expect("statvfs on /");
        assert!(total > 0 && free <= total, "total={total} free={free}");
        assert_eq!(fs_mb("/definitely/not/here"), None);
    }

    #[test]
    fn unknown_node_is_not_refused() {
        let need = Need {
            volume_mb: 10_000,
            rootfs_mb: 4096,
        };
        assert_eq!(why_not_fit(None, 0, &need, &POLICY), None);
        let partial = NodeCapacity {
            disk_total_mb: None,
            disk_free_mb: None,
            rootfs_total_mb: None,
            rootfs_free_mb: None,
            reported_at: Utc::now(),
        };
        assert_eq!(why_not_fit(Some(&partial), 0, &need, &POLICY), None);
    }

    #[test]
    fn fits_when_allocation_and_rootfs_have_room() {
        // 100 GB volumes disk, 23 GB allocated, 10 GB requested; 98 GB root with 45 GB free
        let c = cap((102_400, 98_000), (100_352, 46_080));
        let need = Need {
            volume_mb: 10_240,
            rootfs_mb: 4096,
        };
        assert_eq!(why_not_fit(Some(&c), 23_552, &need, &POLICY), None);
    }

    #[test]
    fn allocation_counts_even_when_disk_is_empty() {
        // Nothing written yet, but 90 GB of 100 GB already promised: a 10 GB volume does not fit.
        let c = cap((102_400, 102_000), (100_352, 46_080));
        let need = Need {
            volume_mb: 10_240,
            rootfs_mb: 4096,
        };
        let why = why_not_fit(Some(&c), 92_160, &need, &POLICY).unwrap();
        assert!(
            why.starts_with("volumes: 92160 MB already allocated"),
            "{why}"
        );
    }

    #[test]
    fn actual_free_space_is_also_checked() {
        // Allocation would allow it, but the disk is nearly full (something outside quotas).
        let c = cap((102_400, 2_000), (100_352, 46_080));
        let need = Need {
            volume_mb: 10_240,
            rootfs_mb: 4096,
        };
        assert_eq!(
            why_not_fit(Some(&c), 0, &need, &POLICY).as_deref(),
            Some("volumes: 2000 MB free, 10240 MB requested")
        );
    }

    #[test]
    fn rootfs_needs_cap_plus_reserve() {
        // Root disk 100 GB, 12 GB free: 4 GB cap + 10 GB reserve does not fit.
        let c = cap((102_400, 90_000), (102_400, 12_288));
        let need = Need {
            volume_mb: 0,
            rootfs_mb: 4096,
        };
        assert_eq!(
            why_not_fit(Some(&c), 0, &need, &POLICY).as_deref(),
            Some("rootfs: 12288 MB free, 4096 MB needed plus 10240 MB reserve")
        );
        let roomy = cap((102_400, 90_000), (102_400, 20_480));
        assert_eq!(why_not_fit(Some(&roomy), 0, &need, &POLICY), None);
    }

    #[test]
    fn no_volume_skips_the_volume_checks() {
        let full = cap((102_400, 0), (102_400, 50_000));
        let need = Need {
            volume_mb: 0,
            rootfs_mb: 4096,
        };
        assert_eq!(why_not_fit(Some(&full), 102_400, &need, &POLICY), None);
    }

    #[test]
    fn several_reasons_are_joined() {
        let c = cap((10_240, 100), (10_240, 100));
        let need = Need {
            volume_mb: 1024,
            rootfs_mb: 4096,
        };
        let why = why_not_fit(Some(&c), 9_000, &need, &POLICY).unwrap();
        assert_eq!(why.matches("; ").count(), 2, "{why}");
    }
}

#[cfg(test)]
mod heartbeat_compat_tests {
    use super::*;

    /// A controller must keep reading heartbeats from agents that predate the
    /// runtime and network-mode fields, and an old controller must ignore them.
    #[test]
    fn heartbeats_without_runtime_still_parse() {
        let mut json = serde_json::to_value(collect()).unwrap();
        let obj = json.as_object_mut().unwrap();
        assert!(obj.remove("runtime").is_some());
        assert!(obj.remove("network_mode").is_some());
        let old: NodeMetrics = serde_json::from_value(json).unwrap();
        assert_eq!(old.runtime, None);
        assert_eq!(old.network_mode, None);
    }
}
