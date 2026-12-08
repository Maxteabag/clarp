use std::collections::HashMap;
use std::io;
use std::path::Path;

use clarp_shim::process_stat::Process;

pub(super) struct StopTree {
    leader: i32,
    // Keep identities after reparenting. Only a verified descendant can become a root
    // for discovering more descendants.
    owned: HashMap<i32, u64>,
}

impl StopTree {
    pub(super) fn new(proc: &Path, leader: i32) -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let root = Process::read(proc, leader)?;
        Some(Self {
            leader,
            owned: HashMap::from([(root.pid, root.start)]),
        })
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
                    && child.start >= parent.start
                    && self.owned.insert(child.pid, child.start) != Some(child.start)
                {
                    parents.push(child);
                }
            }
        }
        let group_alive = processes.iter().any(|p| p.alive && p.group == self.leader);
        let descendants = processes
            .into_iter()
            .filter(|p| p.alive && p.pid != self.leader && self.owned.get(&p.pid) == Some(&p.start))
            .collect();
        Some((group_alive, descendants))
    }
}

#[cfg(target_os = "linux")]
pub(super) fn kill_exact(proc: &Path, process: Process) -> io::Result<()> {
    use rustix::io::Errno;
    use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};

    let Some(pid) = Pid::from_raw(process.pid) else {
        return Ok(());
    };
    let fd = match pidfd_open(pid, PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(Errno::SRCH) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if !process.is_still(proc) {
        return Ok(());
    }
    match pidfd_send_signal(&fd, Signal::KILL) {
        Ok(()) | Err(Errno::SRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn kill_exact(_: &Path, _: Process) -> io::Result<()> {
    Ok(())
}
