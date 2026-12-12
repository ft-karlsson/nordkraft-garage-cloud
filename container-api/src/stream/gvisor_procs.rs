//! Signalling a process that was started with exec inside a gVisor sandbox.
//!
//! Nordkraft runs gVisor under containerd's ordinary (runc) shim, with `runsc`
//! as the runtime binary. That shim kills an exec'd process by signalling the
//! host pid it started, which for gVisor is a `runsc-exec` helper outside the
//! sandbox. The helper dies; the process inside runs on, and holds the
//! session's stdio open until it ends by itself. A timeout that does not stop
//! the process is not a timeout.
//!
//! gVisor can signal inside the sandbox (`runsc kill --pgid`), but only by the
//! pid as seen inside, which the shim never learns. So this module finds it:
//! a process started with exec has no parent inside the sandbox and leads a
//! process group of its own, and its children stay in that group. Exec starts
//! are serialised per container; the one new group leader that appears across
//! a start is the process just started, and its group is the whole tree.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{Mutex, OwnedMutexGuard};
use tracing::debug;

pub struct GvisorProcs {
    runsc: PathBuf,
    /// The state directory the shim runs `runsc` with, per containerd namespace.
    root: PathBuf,
    start_locks: std::sync::Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl GvisorProcs {
    pub fn new(runsc: impl Into<PathBuf>, namespace: &str) -> Self {
        Self {
            runsc: runsc.into(),
            root: PathBuf::from("/run/containerd/runc").join(namespace),
            start_locks: std::sync::Mutex::new(HashMap::new()),
        }
    }

    /// Hold this across "look, start, look again" for one container.
    pub async fn start_lock(&self, container_id: &str) -> OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.start_locks.lock().unwrap_or_else(|e| e.into_inner());
            locks.retain(|_, l| Arc::strong_count(l) > 1);
            locks.entry(container_id.to_string()).or_default().clone()
        };
        lock.lock_owned().await
    }

    /// The processes inside the sandbox that were started with exec, by pid as
    /// seen inside. None when the container is not a gVisor sandbox (a
    /// container from before the node's runtime changed) or cannot be listed.
    pub async fn exec_leaders(&self, container_id: &str) -> Option<HashSet<u32>> {
        let out = tokio::process::Command::new(&self.runsc)
            .arg("--root")
            .arg(&self.root)
            .args(["debug", "--ps", container_id])
            .output()
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        parse_exec_leaders(&String::from_utf8_lossy(&out.stdout)).or_else(|| {
            // Older releases print the table on stderr.
            parse_exec_leaders(&String::from_utf8_lossy(&out.stderr))
        })
    }

    /// Send `signal` to every process in a group inside the sandbox.
    pub async fn signal_group(
        &self,
        container_id: &str,
        pgid: u32,
        signal: i32,
    ) -> Result<(), String> {
        let out = tokio::process::Command::new(&self.runsc)
            .arg("--root")
            .arg(&self.root)
            .args(["kill", "--pgid", &pgid.to_string(), container_id])
            .arg(signal_name(signal))
            .output()
            .await
            .map_err(|e| format!("runsc kill: {e}"))?;
        if out.status.success() {
            debug!("gVisor: signal {signal} to group {pgid} in {container_id}");
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
}

/// The name `runsc kill` takes for a signal number.
fn signal_name(signal: i32) -> String {
    match signal {
        1 => "HUP".into(),
        2 => "INT".into(),
        3 => "QUIT".into(),
        9 => "KILL".into(),
        15 => "TERM".into(),
        n => n.to_string(),
    }
}

/// Group leaders without a parent, other than the container's own first
/// process, from the table `runsc debug --ps` prints:
///
/// ```text
/// UID       PID       PPID      PGID      C         TTY       STIME     TIME      CMD
/// 0         1         0         1         0         ?         19:50     0s        nginx
/// 0         36        0         36        0         ?         19:50     0s        sh
/// 0         37        36        36        0         ?         19:50     0s        sleep
/// ```
///
/// None when there is no such table in `output`.
pub fn parse_exec_leaders(output: &str) -> Option<HashSet<u32>> {
    let mut lines = output.lines().skip_while(|l| {
        let mut cols = l.split_whitespace();
        cols.next() != Some("UID") || !l.contains("PPID")
    });
    let header: Vec<&str> = lines.next()?.split_whitespace().collect();
    let col = |name: &str| header.iter().position(|h| *h == name);
    let (pid_i, ppid_i, pgid_i) = (col("PID")?, col("PPID")?, col("PGID")?);

    Some(
        lines
            .filter_map(|line| {
                let cols: Vec<&str> = line.split_whitespace().collect();
                let num = |i: usize| cols.get(i)?.parse::<u32>().ok();
                let (pid, ppid, pgid) = (num(pid_i)?, num(ppid_i)?, num(pgid_i)?);
                (ppid == 0 && pid != 1 && pgid == pid).then_some(pid)
            })
            .collect(),
    )
}

/// The process that appeared across an exec start: the one leader in `after`
/// that was not in `before`. None when there is none (it already ended) or
/// more than one (something else started a process in the same instant; then
/// nothing is guessed).
pub fn started_between(before: &HashSet<u32>, after: &HashSet<u32>) -> Option<u32> {
    let mut new = after.difference(before);
    match (new.next(), new.next()) {
        (Some(pid), None) => Some(*pid),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: &str = "\
Note: this is the sandbox process that runs the container.
UID       PID       PPID      PGID      C         TTY       STIME     TIME      CMD
0         1         0         1         0         ?         19:50     0s        nginx
0         35        0         35        0         ?         19:50     0s        sleep
0         36        0         36        0         ?         19:50     0s        sh
0         37        36        36        0         ?         19:50     0s        sleep
101       31        1         1         0         ?         19:49     0s        nginx
";

    #[test]
    fn exec_started_processes_are_the_parentless_group_leaders() {
        let leaders = parse_exec_leaders(TABLE).unwrap();
        assert_eq!(leaders, HashSet::from([35, 36]));
    }

    #[test]
    fn the_containers_own_first_process_and_children_are_never_leaders() {
        let leaders = parse_exec_leaders(TABLE).unwrap();
        assert!(!leaders.contains(&1), "pid 1 is the container itself");
        assert!(!leaders.contains(&37), "a child shares its parent's group");
        assert!(!leaders.contains(&31), "a worker of pid 1");
    }

    #[test]
    fn output_without_a_process_table_is_none() {
        assert_eq!(parse_exec_leaders(""), None);
        assert_eq!(
            parse_exec_leaders("PID       SANDBOX\n9318      7f7580\n"),
            None,
            "`runsc ps` lists the sandbox, not the processes inside"
        );
        assert_eq!(
            parse_exec_leaders("FetchSpec failed: loading container"),
            None
        );
    }

    #[test]
    fn a_table_with_only_the_container_has_no_leaders() {
        let t = "UID PID PPID PGID C TTY STIME TIME CMD\n0 1 0 1 0 ? 19:50 0s nginx\n";
        assert_eq!(parse_exec_leaders(t), Some(HashSet::new()));
    }

    #[test]
    fn the_new_leader_is_the_process_just_started() {
        let before = HashSet::from([35]);
        assert_eq!(started_between(&before, &HashSet::from([35, 36])), Some(36));
        // already gone again: nothing to signal
        assert_eq!(started_between(&before, &HashSet::from([35])), None);
        // two new at once: never guess which is ours
        assert_eq!(started_between(&before, &HashSet::from([35, 36, 40])), None);
        // an older one ended meanwhile
        assert_eq!(started_between(&before, &HashSet::from([36])), Some(36));
    }

    #[test]
    fn signals_are_named_the_way_runsc_takes_them() {
        assert_eq!(signal_name(9), "KILL");
        assert_eq!(signal_name(15), "TERM");
        assert_eq!(signal_name(10), "10");
    }
}
