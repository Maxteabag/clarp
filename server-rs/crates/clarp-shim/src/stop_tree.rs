use std::collections::HashMap;
use std::io;
use std::path::Path;

use clarp_shim::process_stat::Process;
use nix::sys::signal::Signal;

pub(super) struct StopTree {
    leader: Process,
    // Keep identities after reparenting. Only a verified descendant can become a root
    // for discovering more descendants.
    owned: HashMap<i32, u64>,
}

impl StopTree {
    pub(super) fn new(root: Process) -> Self {
        Self {
            leader: root,
            owned: HashMap::from([(root.pid, root.start)]),
        }
    }

    pub(super) fn remaining(&mut self, proc: &Path) -> Option<(bool, Vec<Process>)> {
        let processes = Process::scan(proc)?;
        let owns = |process: &Process| self.owned.get(&process.pid) == Some(&process.start);
        let mut parents: Vec<_> = processes.iter().copied().filter(owns).collect();
        while let Some(parent) = parents.pop() {
            // A /proc walk is not atomic. Check the parent still has the identity we
            // traversed before letting its sampled children into the owned set.
            if !parent.is_still(proc) {
                continue;
            }
            for &child in &processes {
                if child.parent == parent.pid
                    && child.pid != self.leader.pid
                    && child.start >= parent.start
                    && self.owned.insert(child.pid, child.start) != Some(child.start)
                {
                    parents.push(child);
                }
            }
        }
        // waitid leaves the original leader in /proc until the Stop is done.
        // A zombie still reserves the group's number while its members exit.
        let group_alive = self.leader.is_still(proc)
            && processes
                .iter()
                .any(|p| p.alive && p.group == self.leader.pid);
        let descendants = processes
            .into_iter()
            .filter(|p| {
                p.alive && p.pid != self.leader.pid && self.owned.get(&p.pid) == Some(&p.start)
            })
            .collect();
        Some((group_alive, descendants))
    }
}

#[cfg(target_os = "linux")]
pub(super) fn signal_exact(proc: &Path, process: Process, signal: Signal) -> io::Result<bool> {
    use rustix::io::Errno;
    use rustix::process::{Pid, PidfdFlags, Signal as PidfdSignal, pidfd_open, pidfd_send_signal};

    let signal = PidfdSignal::from_named_raw(signal as i32)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unknown signal"))?;
    let Some(pid) = Pid::from_raw(process.pid) else {
        return Ok(false);
    };
    let fd = match pidfd_open(pid, PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(Errno::SRCH) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if !process.is_still(proc) {
        return Ok(false);
    }
    match pidfd_send_signal(&fd, signal) {
        Ok(()) => Ok(true),
        Err(Errno::SRCH) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn signal_exact(_: &Path, _: Process, _: Signal) -> io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_leader_is_rejected_and_proven_descendants_still_anchor_discovery() {
        let proc = std::env::temp_dir().join(format!("clarp-stop-tree-{}", std::process::id()));
        let write_stat = |pid: i32, parent: i32, group: i32, start: u64| {
            let dir = proc.join(pid.to_string());
            std::fs::create_dir_all(&dir).unwrap();
            let unused = "0 ".repeat(16);
            std::fs::write(
                dir.join("stat"),
                format!("{pid} (test process) S {parent} {group} {unused}{start}\n"),
            )
            .unwrap();
        };

        write_stat(41, 40, 41, 100);
        let launch_root = Process::read(&proc, 41).unwrap();
        let mut active_stop = StopTree::new(launch_root);
        write_stat(42, 41, 42, 101);
        let (original_group, proven) = active_stop.remaining(&proc).unwrap();

        // A later Stop cannot use the replacement as its root. A Stop already
        // in progress can still follow the reparented, proven descendant.
        write_stat(41, 1, 41, 200);
        write_stat(44, 41, 41, 201);
        write_stat(42, 1, 42, 101);
        write_stat(43, 42, 42, 202);
        let (reused_group, unproven) = StopTree::new(launch_root).remaining(&proc).unwrap();
        let (group_after_reuse, remaining) = active_stop.remaining(&proc).unwrap();
        std::fs::remove_dir_all(&proc).unwrap();

        assert!(original_group);
        assert_eq!(proven.iter().map(|p| p.pid).collect::<Vec<_>>(), [42]);
        assert!(!reused_group);
        assert!(unproven.is_empty());
        assert!(!group_after_reuse);
        let mut pids: Vec<_> = remaining.iter().map(|p| p.pid).collect();
        pids.sort_unstable();
        assert_eq!(pids, [42, 43]);
    }
}
