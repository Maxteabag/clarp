use std::path::Path;

/// A process as seen in `/proc`; its PID and start time identify it across reads.
#[derive(Clone, Copy)]
pub struct Process {
    pub pid: i32,
    pub parent: i32,
    pub group: i32,
    pub start: u64,
    pub alive: bool,
}

impl Process {
    pub fn read(proc: &Path, pid: i32) -> Option<Self> {
        let stat = std::fs::read_to_string(proc.join(pid.to_string()).join("stat")).ok()?;
        // The name can contain spaces and brackets. The start time is field 22.
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
        let alive = !matches!(fields.next()?, "Z" | "X");
        let parent = fields.next()?.parse().ok()?;
        let group = fields.next()?.parse().ok()?;
        let start = fields.nth(16)?.parse().ok()?;
        Some(Self {
            pid,
            parent,
            group,
            start,
            alive,
        })
    }

    pub fn scan(proc: &Path) -> Option<Vec<Self>> {
        Some(
            std::fs::read_dir(proc)
                .ok()?
                .flatten()
                .filter_map(|entry| {
                    let pid = entry.file_name().to_str()?.parse().ok()?;
                    Self::read(proc, pid)
                })
                .collect(),
        )
    }

    pub fn is_still(self, proc: &Path) -> bool {
        Self::read(proc, self.pid).is_some_and(|current| current.start == self.start)
    }
}
