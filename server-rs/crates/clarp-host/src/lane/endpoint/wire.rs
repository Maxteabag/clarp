use std::io::{self, BufRead, Read};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;

use super::super::*;
use super::*;

/// Starts a lane in place of one that has just left (refused for its login, or idle and of
/// another login): a start that fails, which may be one that still found the old lane's owner
/// there a moment after it was seen gone, is tried once more once that owner has let go. All of
/// it within `bound`, counted from before the first try, so a start's own wait and this one
/// never add up: on a turn's path [`TURN_LEAVE_WAIT`]. Never more than twice (issues 857, 860).
pub(crate) fn start_once_more<T>(
    lane: &Endpoint,
    bound: Duration,
    mut start: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let until = Instant::now() + bound;
    match start() {
        Err(first) => {
            if lane.released_by(until).unwrap_or(false) {
                eprintln!(
                    "clarp-host: a {} lane start is tried once more: {first}",
                    lane.tool.name()
                );
                start()
            } else {
                Err(first)
            }
        }
        started => started,
    }
}

/// An attempt is offered to a lane once more when the first offer `first` failed and nothing of
/// it reached the tool (its `spool` is not there): the login changed and the lane left, or an
/// idle lane left between the look and the offer (its own idle time, another agent's room). A
/// lane that refused for its login is on its way out and is waited for; any other may still be
/// there, and is looked at again by `again` rather than waited for.
/// - A chat turn (`turn`) waits at most [`TURN_LEAVE_WAIT`] and ends nothing: a lane that has
///   not let go by then is left to leave on its own (and ended in the background should it
///   hang), and the refusal comes back, so the turn runs in a process of its own (issue 861).
/// - Anything else (a goal's attempt, which no process of its own can run) waits as a
///   retirement does: one that does not let go in time is ended by its process id, and `again`
///   finds out whether it has gone.
pub(crate) fn once_more<T>(
    first: io::Result<T>,
    spool: &Path,
    lane: &Endpoint,
    turn: bool,
    again: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    match first {
        Err(error) if !spool.try_exists().unwrap_or(true) => {
            if LoginChanged::is(&error) {
                if turn {
                    if !lane.gone_within(TURN_LEAVE_WAIT)? {
                        return Err(error);
                    }
                } else {
                    lane.let_go_within(Instant::now() + LEAVE_WAIT, true)?;
                }
            }
            again()
        }
        other => other,
    }
}

/// Keeps this Host's lanes, of every tool, the one about to start (`own`) included, within the
/// limits of `room`: at most `room.most` of them, holding at most `room.budget` bytes together,
/// and in auto with the machine's free memory, less the new lane's typical size, at or above the
/// reserve, each lane that leaves giving back what it weighed (issue 792).
/// A lane counts at what it weighed itself (`Status::memory_bytes`), or at its tool's typical
/// size where it has not said one or said nothing (its `/proc` could not be read); the one about
/// to start at its typical size. The idle lanes that held no turn the longest are asked to leave
/// first, until both limits hold. A lane that runs a turn, or whose work may continue, refuses
/// and counts. Read only when a lane is about to start. The Host reads no `/proc` here: each
/// lane weighed itself, in its own process. Answers whether both limits hold with the new lane
/// counted: `false` when the lanes that are left all run work.
///
/// The owner's agents come first (his rule of 25 Nov 2026). The idle lanes of agents he is not
/// talking with leave first, longest idle first, then idle lanes of his, longest idle first. A
/// lane for an agent of his may send any idle lane away; a lane of the agents' own may send
/// away only idle lanes of the agents' own, so it never takes a lane the owner's next turn is
/// about to use. A start of his is counted at the [`gate`] before it looks at the lanes: a start
/// of the agents' own that chooses while his is still looking leaves room for his, so where one
/// place can be made it is his. Nobody waits for another's start.
///
/// What may leave is reckoned first. A lane that is not `needed` sends nothing away unless what
/// may leave makes room for it, within the limits or in the place of idle lanes: a start that
/// will not happen ends no lane. A `needed` lane starts whatever the answer, so it sends away
/// what it may, toward the limits. Only a lane that left counts as a place: one that refused,
/// said nothing, or had gone before it was asked does not, nor one some start merely chose, and
/// a plan within the limits is checked against the limits again once they were asked, never
/// taken as paid.
///
/// What a start looked at may be stale by the time it chooses or settles: other starts may have
/// sent lanes it counted away, and been let start lanes it does not see yet. Both are reconciled
/// at the [`gate`] from what it keeps of every start, so two starts never take one place and no
/// lane that left is counted again. The place a start is given counts for every other start
/// until its lane listens or its launch fails ([`gate::Admission`]). `None` when no place could
/// be made; a `needed` lane is always given one.

#[derive(serde::Deserialize)]
struct Reply<T> {
    state: Option<T>,
    error: Option<String>,
    #[serde(default)]
    code: Option<String>,
}

/// A refusal for a changed login is a [`LoginChanged`]: the lane has left, and nothing of the
/// attempt reached the tool.
pub(in crate::lane) fn replied<T: DeserializeOwned>(input: &mut impl BufRead, tool: Tool) -> io::Result<T> {
    let reply: Reply<T> = serde_json::from_slice(&line(input, tool)?).map_err(io::Error::other)?;
    let login_changed = reply.code.as_deref() == Some(LOGIN_CHANGED);
    reply.state.ok_or_else(|| {
        let words = reply
            .error
            .unwrap_or_else(|| format!("{} lane supplied no state", tool.name()));
        if login_changed {
            io::Error::other(LoginChanged(words))
        } else {
            io::Error::other(words)
        }
    })
}

pub(super) fn line(input: &mut impl BufRead, tool: Tool) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    input.take(MAX_STATE).read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("{} lane connection closed", tool.name()),
        ));
    }
    Ok(line)
}

/// Whether a lane asked to leave on `stream` left for that ask, decided by `until` at the latest:
/// it said it goes, in one whole line of at most [`MAX_STATE`] bytes that came before `until`, or
/// it was seen to have `left` (its socket gone) since it was asked. Each read waits at most
/// [`LEAVING_LOOK`], and never past `until`, which is not moved by what arrives: a lane that keeps
/// sending part of a line is cut off at `until` as one that says nothing is, and one that sends
/// more than an answer can be is cut off as soon as it has, with no more than that kept. Part of
/// a line is no answer, whether the connection ends right after it or later; a refusal is none
/// either.
pub(in crate::lane) fn said_it_goes(
    stream: &mut UnixStream,
    tool: Tool,
    until: Instant,
    left: impl Fn() -> bool,
) -> bool {
    let most = usize::try_from(MAX_STATE).unwrap_or(usize::MAX);
    // Bytes, kept across the reads: an answer may arrive in parts.
    let mut said = Vec::new();
    let mut part = [0; 8 * 1024];
    loop {
        let rest = until.saturating_duration_since(Instant::now());
        let room = most.saturating_sub(said.len()).min(part.len());
        if rest.is_zero()
            || room == 0
            || stream
                .set_read_timeout(Some(rest.min(LEAVING_LOOK)))
                .is_err()
        {
            return left();
        }
        match stream.read(&mut part[..room]) {
            Ok(0) => return left(),
            Ok(read) => {
                let from = said.len();
                said.extend_from_slice(&part[..read]);
                if Instant::now() >= until {
                    return left();
                }
                if let Some(end) = said[from..].iter().position(|byte| *byte == b'\n') {
                    return replied::<Status>(&mut &said[..=from + end], tool).is_ok();
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            // On its way out: its socket is gone, and its answer may wait for its exit.
            Err(error) if unanswered(&error) => {
                if left() {
                    return true;
                }
            }
            Err(_) => return left(),
        }
    }
}

/// A socket nobody listens on any more, or a connection closed without an answer: what a lane
/// on its way out gives, which is no refusal. A lane stops answering before it ends its tool.
pub(in crate::lane) fn gone(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
    )
}

/// An answer that did not come in time: from a lane that said it was idle, one on its way out
/// (its answer to a retirement comes only once it has gone); from any other, perhaps a busy one.
pub(in crate::lane) fn unanswered(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Whether an id may be signalled: never one that would reach more than one process or group by
/// itself (0, 1), nor this Host's own process or group.
pub(in crate::lane) fn may_signal(id: u32) -> bool {
    id > 1
        && id != std::process::id()
        && i32::try_from(id).is_ok_and(|raw| raw != nix::unistd::getpgrp().as_raw())
}

/// A handle on the process `pid` (`pidfd`), through which it is signalled whatever its id comes
/// to name. `Err`: the process is gone. `Ok(None)`: this kernel has no handles on processes.
pub(in crate::lane) fn handle_on(pid: u32) -> io::Result<Option<std::os::fd::OwnedFd>> {
    let Ok(raw) = i32::try_from(pid) else {
        return Ok(None);
    };
    let Some(id) = rustix::process::Pid::from_raw(raw) else {
        return Ok(None);
    };
    #[cfg(target_os = "linux")]
    {
        match rustix::process::pidfd_open(id, rustix::process::PidfdFlags::empty()) {
            Ok(handle) => Ok(Some(handle)),
            Err(error) if error == rustix::io::Errno::SRCH => Err(io::Error::from(error)),
            Err(_) => Ok(None),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        match rustix::process::test_kill_process(id) {
            Err(error) if error == rustix::io::Errno::SRCH => Err(io::Error::from(error)),
            _ => Ok(None),
        }
    }
}

/// Whether the process a handle (`pidfd`) is on has ended: its handle is readable then.
pub(in crate::lane) fn ended(process: &std::os::fd::OwnedFd) -> bool {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::AsFd;
    let mut looked = [PollFd::new(process.as_fd(), PollFlags::POLLIN)];
    let ready = poll(&mut looked, PollTimeout::ZERO);
    ready.is_ok_and(|ready| ready > 0)
}

/// Ends with SIGKILL a lane's tool's process `group` (whose leader was checked to be the lane's
/// child, and keeps its id until the lane reaps it), or, on a kernel without handles on
/// processes, the lane's process `id`, which the kernel named as its lock's holder right before.
/// The lane's process is otherwise signalled through its handle (`pidfd`).
pub(in crate::lane) fn signal(id: u32, group: bool) {
    let Ok(raw) = i32::try_from(id) else {
        return;
    };
    let target = nix::unistd::Pid::from_raw(raw);
    let kill = nix::sys::signal::Signal::SIGKILL;
    let _ = if group {
        nix::sys::signal::killpg(target, kill)
    } else {
        nix::sys::signal::kill(target, kill)
    };
}

