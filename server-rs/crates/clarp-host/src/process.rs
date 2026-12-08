//! What the Host can learn of a process on its machine: whether a worker that registered a
//! background job is still the process it was.
//!
//! A pid alone is not a name: it is given out again. A process is named by its pid and its
//! **start token**, the machine's boot and the moment the process started, exactly as the
//! Python Host names it (`server/lib/background_job_process.py`), so that a job registered
//! under one Host's tool means the same to the other.

use std::sync::atomic::{AtomicBool, Ordering};

/// Result of inspecting and raising the process's open-file descriptor limit (`RLIMIT_NOFILE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFileLimits {
    pub before_soft: Option<u64>,
    pub soft: Option<u64>,
    pub hard: Option<u64>,
    pub raised: bool,
}

/// Raises the process's soft `RLIMIT_NOFILE` up to its hard limit so containers with a default
/// 1,024 soft limit do not run out of file descriptors as the agent count grows (issue 914).
pub fn raise_nofile_limit() -> OpenFileLimits {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

    let before = getrlimit(Resource::Nofile);
    if before.current != before.maximum {
        let target = Rlimit {
            current: before.maximum,
            maximum: before.maximum,
        };
        if setrlimit(Resource::Nofile, target).is_err() {
            // Some kernels (notably macOS when `maximum` is `RLIM_INFINITY`) refuse raising
            // the soft limit directly to infinity; try practical high ceilings within `maximum`.
            for candidate in [65_536u64, 10_240u64] {
                let above_current = before.current.is_some_and(|cur| cur < candidate);
                let within_max = before.maximum.is_none_or(|max| max >= candidate);
                if above_current
                    && within_max
                    && setrlimit(
                        Resource::Nofile,
                        Rlimit {
                            current: Some(candidate),
                            maximum: before.maximum,
                        },
                    )
                    .is_ok()
                {
                    break;
                }
            }
        }
    }
    let after = getrlimit(Resource::Nofile);
    OpenFileLimits {
        before_soft: before.current,
        soft: after.current,
        hard: after.maximum,
        raised: after.current != before.current,
    }
}

fn format_rlimit(value: Option<u64>) -> String {
    match value {
        Some(n) => n.to_string(),
        None => "unlimited".to_string(),
    }
}

/// Formats the startup log line for `RLIMIT_NOFILE`, showing both soft and hard limits.
pub fn format_nofile_startup(limits: OpenFileLimits) -> String {
    let soft = format_rlimit(limits.soft);
    let hard = format_rlimit(limits.hard);
    if limits.raised {
        let before = format_rlimit(limits.before_soft);
        format!(
            "clarp-host: open-file limit (RLIMIT_NOFILE) raised: soft={soft} hard={hard} (was soft={before})"
        )
    } else {
        format!("clarp-host: open-file limit (RLIMIT_NOFILE): soft={soft} hard={hard}")
    }
}

/// Current soft `RLIMIT_NOFILE` of this process (`None` if unlimited).
pub fn nofile_soft_limit() -> Option<u64> {
    rustix::process::getrlimit(rustix::process::Resource::Nofile).current
}

/// Number of file descriptors currently held open by this process.
pub fn open_fd_count() -> Option<u64> {
    for dir in ["/proc/self/fd", "/dev/fd"] {
        if let Ok(entries) = std::fs::read_dir(dir) {
            let count = entries.filter_map(Result::ok).count() as u64;
            // Subtract the directory reader descriptor opened by `read_dir`.
            return Some(count.saturating_sub(1));
        }
    }
    None
}

/// Formats the one-time warning when open file descriptors reach 80% of the soft limit.
pub fn nofile_pressure_warning(open_fds: u64, soft_limit: u64, agents: usize) -> Option<String> {
    if soft_limit == 0 || open_fds.saturating_mul(100) < soft_limit.saturating_mul(80) {
        return None;
    }
    let pct = open_fds.saturating_mul(100) / soft_limit;
    Some(format!(
        "clarp-host: open file descriptors passed 80% of RLIMIT_NOFILE: {open_fds}/{soft_limit} \
         ({pct}%) while holding {agents} agents; raise the container/service open-file limit \
         (e.g. LimitNOFILE=65536 or --ulimit nofile=65536:65536)"
    ))
}

static NOFILE_WARNED: AtomicBool = AtomicBool::new(false);

/// Logs once when open file descriptors pass 80% of the process's soft `RLIMIT_NOFILE`.
pub fn warn_nofile_pressure_once(agents: usize) {
    if NOFILE_WARNED.load(Ordering::Relaxed) {
        return;
    }
    let (Some(open_fds), Some(soft_limit)) = (open_fd_count(), nofile_soft_limit()) else {
        return;
    };
    if let Some(warning) = nofile_pressure_warning(open_fds, soft_limit, agents)
        && NOFILE_WARNED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
            .is_ok()
    {
        eprintln!("{warning}");
    }
}

/// The start token of a process: empty when there is none with this pid.
pub fn start_token(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    let Ok(boot) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") else {
        return String::new();
    };
    match after_name(pid).and_then(|fields| fields.get(19).cloned()) {
        Some(started) => format!("{}:{started}", boot.trim()),
        None => String::new(),
    }
}

/// The fields of `/proc/<pid>/stat` after the process's name, which may itself hold spaces
/// and brackets: everything after the last `)`.
fn after_name(pid: u32) -> Option<Vec<String>> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, tail) = raw.rsplit_once(')')?;
    Some(tail.split_whitespace().map(str::to_string).collect())
}

/// Whether the process that had this pid and this start token is still running.
pub fn is_alive(pid: u32, token: &str) -> bool {
    if token.is_empty() || start_token(pid) != token {
        return false;
    }
    // A zombie has ended; only its entry is still there.
    after_name(pid)
        .and_then(|fields| fields.first().cloned())
        .is_some_and(|state| !state.starts_with('Z') && !state.starts_with('X'))
}

fn command_args(pid: u32) -> Vec<String> {
    use std::io::Read as _;
    let Ok(file) = std::fs::File::open(format!("/proc/{pid}/cmdline")) else {
        return Vec::new();
    };
    let mut raw = Vec::new();
    if file.take(4096).read_to_end(&mut raw).is_err() {
        return Vec::new();
    }
    raw.split(|byte| *byte == 0)
        .filter(|word| !word.is_empty())
        .map(|word| String::from_utf8_lossy(word).into_owned())
        .collect()
}

/// The command line a process was started with, its words joined by spaces.
pub fn command_line(pid: u32) -> String {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|raw| {
            raw.split(|byte| *byte == 0)
                .filter(|word| !word.is_empty())
                .map(|word| String::from_utf8_lossy(word).into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

/// Observe the commands beneath the worker for this generation, without
/// reading a log or treating a future shell command as active.
pub(crate) fn worker_commands<T>(
    worker: &clarp_kernel::jobs::Worker,
    step: impl Fn(&[String]) -> Option<T>,
) -> Option<Vec<(T, i64)>> {
    use nix::unistd::{SysconfVar, sysconf};
    use std::collections::VecDeque;
    if !is_alive(worker.pid, &worker.start_token) {
        return None;
    }
    let hz = sysconf(SysconfVar::CLK_TCK).ok()??;
    let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
    let seconds: f64 = uptime.split_whitespace().next()?.parse().ok()?;
    if hz <= 0 || !seconds.is_finite() {
        return None;
    }
    let mut pending = VecDeque::from([(worker.pid, None)]);
    let mut commands = Vec::new();
    // A small, bounded read from a watcher pass. An incomplete tree is
    // insufficient evidence to say its check is holding a release.
    for _ in 0..32 {
        let Some((pid, parent)) = pending.pop_front() else {
            break;
        };
        let fields = after_name(pid)?;
        if let Some(parent) = parent
            && fields.get(1)?.parse::<u32>().ok()? != parent
        {
            return None;
        }
        let started: f64 = fields.get(19)?.parse().ok()?;
        let args = command_args(pid);
        if let Some(step) = step(&args) {
            let elapsed_ms = ((seconds - started / hz as f64) * 1000.0).max(0.0) as i64;
            commands.push((step, elapsed_ms));
            continue;
        }
        let children = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).ok()?;
        pending.extend(
            children
                .split_whitespace()
                .filter_map(|word| word.parse::<u32>().ok().map(|child| (child, Some(pid)))),
        );
    }
    (pending.is_empty() && is_alive(worker.pid, &worker.start_token)).then_some(commands)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_process_is_named_by_its_pid_and_when_it_started() {
        let me = std::process::id();
        let token = start_token(me);
        assert!(token.contains(':'), "the boot and the start: {token}");
        assert_eq!(token, start_token(me), "the same every time it is asked");
        assert!(is_alive(me, &token));
        assert!(
            !is_alive(me, "another-boot:1"),
            "another process had this pid"
        );
        assert!(!is_alive(me, ""));
        assert_eq!(start_token(0), "");
        // A pid nobody has: far above what a machine gives out.
        assert_eq!(start_token(4_000_000_000), "");
        assert!(!is_alive(4_000_000_000, &token));
        assert!(!command_line(me).is_empty());
    }

    #[test]
    fn a_process_that_ended_is_not_alive_under_its_old_name() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        let token = start_token(pid);
        assert!(is_alive(pid, &token));
        // A child is its parent's program until it has become its own.
        let became_itself = (0..400).any(|_| {
            let is_sleep = command_line(pid).starts_with("sleep");
            if !is_sleep {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            is_sleep
        });
        assert!(became_itself, "{}", command_line(pid));
        child.kill().unwrap();
        // Killed and not yet reaped: a zombie, which is not alive.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!is_alive(pid, &token));
        child.wait().unwrap();
        assert!(!is_alive(pid, &token));
    }

    #[test]
    fn nofile_pressure_warning_triggers_at_eighty_percent_and_names_counts() {
        assert_eq!(nofile_pressure_warning(0, 0, 10), None);
        assert_eq!(nofile_pressure_warning(819, 1024, 270), None);
        let warn = nofile_pressure_warning(820, 1024, 274).expect("warning at 80%");
        assert!(warn.contains("820/1024"), "{warn}");
        assert!(warn.contains("274 agents"), "{warn}");
        assert!(warn.contains("80%"), "{warn}");
        let exact = nofile_pressure_warning(800, 1000, 260).expect("warning at exact 80%");
        assert!(exact.contains("800/1000"), "{exact}");
        assert!(exact.contains("260 agents"), "{exact}");
    }

    #[test]
    fn raise_nofile_limit_and_startup_line_report_both_bounds() {
        let limits = raise_nofile_limit();
        if let (Some(soft), Some(hard)) = (limits.soft, limits.hard) {
            assert!(soft <= hard, "soft={soft} hard={hard}");
        }
        let line = format_nofile_startup(limits);
        assert!(line.contains("soft="), "{line}");
        assert!(line.contains("hard="), "{line}");
        let fds = open_fd_count().expect("open fd count on unix");
        assert!(fds > 0, "process should hold open fds");
        let raised_line = format_nofile_startup(OpenFileLimits {
            before_soft: Some(1024),
            soft: Some(65536),
            hard: Some(65536),
            raised: true,
        });
        assert!(raised_line.contains("raised"), "{raised_line}");
        assert!(raised_line.contains("soft=65536"), "{raised_line}");
        assert!(raised_line.contains("hard=65536"), "{raised_line}");
        assert!(raised_line.contains("was soft=1024"), "{raised_line}");
    }
}
