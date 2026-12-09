//! Spool writer thread, tool stdout/stderr line pumping, stdin forwarding, and pipe polling for
//! `clarp-shim`.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::process::ChildStdin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, PoisonError, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clarp_shim::take_lines;
use clarp_spool::{Entry, MAX_OUTPUT_CHUNK, Record, ShimEvent, SpoolWriter};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

/// How long a hook's report waits for what the tool printed before it. A tool that never
/// stops printing is not waited for.
pub(crate) const HOOK_WAITS: Duration = Duration::from_millis(250);
/// How much of a tool's output is taken at a time.
const READ_AT_ONCE: usize = 64 * 1024;

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Writes one line in the shim's own log. A log nobody reads any more is no reason to stop.
pub(crate) fn log(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

/// What the threads send to the one thread that owns the spool.
pub(crate) enum ToSpool {
    Entry(Entry),
    /// Write, make durable, and tell the sender it is done.
    Now(Entry, Sender<()>),
    /// Durably end this spool, then drop its receiver so later signals and hooks cannot append.
    Last(Entry, Sender<()>),
    /// A connection that wants a newline whenever the spool has grown.
    Follow(UnixStream),
    /// Say how far the spool goes, once everything sent before this is written.
    End(Sender<std::io::Result<u64>>),
    /// Append the durable marker only while the spool still ends at the held fence.
    MarkHeld {
        fence: u64,
        event: ShimEvent,
        done: Sender<std::io::Result<bool>>,
    },
}

/// What is sent to the one thread that owns the tool's standard input.
pub(crate) struct ToStdin {
    data: Vec<u8>,
    written: Option<Sender<bool>>,
}

/// The sole sender. Taking it closes stdin once the writer drains the accepted requests.
pub(crate) struct Input(Mutex<Option<Sender<ToStdin>>>);

impl Input {
    pub(crate) fn open(sender: Sender<ToStdin>) -> Self {
        Self(Mutex::new(Some(sender)))
    }

    #[cfg(test)]
    pub(crate) fn closed() -> Self {
        Self(Mutex::new(None))
    }

    pub(crate) fn send(&self, data: Vec<u8>, written: Option<Sender<bool>>) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|send| send.send(ToStdin { data, written }).is_ok())
    }

    pub(crate) fn close(&self) {
        let _ = self.0.lock().unwrap_or_else(PoisonError::into_inner).take();
    }
}

/// Appends one entry. A spool that cannot be written is a turn nobody will ever read; there is
/// no one to tell but stderr, and the tool goes on regardless.
pub(crate) fn write(writer: &mut SpoolWriter, entry: Entry, durable: bool) -> bool {
    let record = Record { t: now_ms(), entry };
    let written = writer
        .append(&record)
        .and_then(|()| if durable { writer.sync() } else { Ok(()) });
    if let Err(error) = written {
        eprintln!("clarp-shim: cannot write the spool: {error}");
        return false;
    }
    true
}

pub(crate) fn spool_thread(mut writer: SpoolWriter, entries: mpsc::Receiver<ToSpool>) {
    let mut followers: Vec<UnixStream> = Vec::new();
    let mut complete = true;
    for message in entries {
        let last = matches!(&message, ToSpool::Last(..));
        match message {
            ToSpool::Entry(entry) => {
                let durable = matches!(entry, Entry::Shim(_));
                complete &= write(&mut writer, entry, durable);
            }
            ToSpool::Now(entry, done) | ToSpool::Last(entry, done) => {
                complete &= write(&mut writer, entry, true);
                let _ = done.send(());
            }
            ToSpool::Follow(follower) => followers.push(follower),
            ToSpool::End(answer) => {
                let end = if complete {
                    writer.end()
                } else {
                    Err(std::io::Error::other("the spool has an unwritten record"))
                };
                let _ = answer.send(end);
            }
            ToSpool::MarkHeld { fence, event, done } => {
                let mark = if complete {
                    writer.append_at_and_sync(
                        fence,
                        &Record {
                            t: now_ms(),
                            entry: Entry::Shim(event),
                        },
                    )
                } else {
                    Ok(false)
                };
                complete &= mark.is_ok();
                let _ = done.send(mark);
            }
        }
        // Whoever follows is told there is more to read. A follower that is not reading already
        // has a hint waiting and is not waited for; one that is gone is forgotten.
        followers.retain_mut(|follower| match follower.write(b"\n") {
            Ok(_) => true,
            Err(error) => error.kind() == ErrorKind::WouldBlock,
        });
        if last {
            return;
        }
    }
}

/// The order of what the tool prints with what its hooks report.
///
/// The two reach the shim on different ways: output through a pipe, a hook's report through
/// the socket. A hook is the tool's own child and the tool waits for it, so what the tool
/// printed before it called the hook is in the pipe when the hook reports. The spool is the
/// record of the turn, and a record in the wrong order stays wrong: so output is taken from
/// the pipe by whoever holds `turn`, and a hook's report is recorded by whoever holds it
/// while nothing waits in the pipe.
pub(crate) struct Printed {
    pub(crate) turn: Mutex<()>,
    /// The reading end of the tool's stream, to ask whether something waits in it.
    pipe: OwnedFd,
    /// How many bytes the pump holds that are not a whole line yet. Changed only by whoever
    /// holds `turn`.
    pub(crate) partial: AtomicUsize,
}

/// Whether something waits to be read. `wait` waits until something does, or until the other
/// end is closed.
pub(crate) fn waits(fd: BorrowedFd<'_>, wait: bool) -> bool {
    let timeout = if wait {
        PollTimeout::NONE
    } else {
        PollTimeout::ZERO
    };
    loop {
        let mut asked = [PollFd::new(fd, PollFlags::POLLIN)];
        match poll(&mut asked, timeout) {
            Err(Errno::EINTR) => {}
            Err(_) => return false,
            Ok(_) => {
                return asked[0]
                    .revents()
                    .is_some_and(|seen| seen.contains(PollFlags::POLLIN));
            }
        }
    }
}

impl Printed {
    pub(crate) fn new(pipe: OwnedFd) -> Self {
        Self {
            turn: Mutex::new(()),
            pipe,
            partial: AtomicUsize::new(0),
        }
    }

    /// Whether something waits in the pipe. `wait` waits until something does, or until the
    /// tool has closed its end.
    pub(crate) fn waits(&self, wait: bool) -> bool {
        waits(self.pipe.as_fd(), wait)
    }

    /// Records something after every whole line the tool has printed so far.
    pub(crate) fn after_what_was_printed<T>(&self, record: impl FnOnce() -> T) -> T {
        let until = Instant::now() + HOOK_WAITS;
        loop {
            let turn = match self.turn.try_lock() {
                Ok(turn) => Some(turn),
                Err(TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            };
            let late = Instant::now() >= until;
            if late || (turn.is_some() && !self.waits(false)) {
                return record();
            }
            drop(turn);
            std::thread::sleep(Duration::from_micros(200));
        }
    }
}

/// Copies a stream of the tool into the spool, a record per line ([`take_lines`]). With
/// `printed`, the stream is taken a turn at a time, so that a hook's report finds its place in
/// it and a hold can count what was printed.
pub(crate) fn pump(
    mut stream: impl Read,
    to_spool: &Sender<ToSpool>,
    wrap: fn(String) -> Entry,
    printed: Option<&Printed>,
    close_stdin: Option<(&Input, &str)>,
) {
    let mut held = Vec::new();
    let mut chunk = vec![0; READ_AT_ONCE];
    let record = |line: String| {
        if let Some((input, kind)) = close_stdin
            && serde_json::from_str::<serde_json::Value>(&line).is_ok_and(|event| {
                event.get("type").and_then(serde_json::Value::as_str) == Some(kind)
            })
        {
            input.close();
        }
        to_spool.send(ToSpool::Entry(wrap(line))).is_ok()
    };
    loop {
        // Waiting for the tool is done without the turn: a hook is not kept waiting by a
        // tool that prints nothing.
        let turn = printed.map(|printed| {
            printed.waits(true);
            printed.turn.lock().unwrap_or_else(PoisonError::into_inner)
        });
        let read = match stream.read(&mut chunk) {
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(_) => 0,
        };
        if read == 0 {
            // What the tool printed last, without the end of a line, recorded in the same turn.
            if !held.is_empty() {
                record(String::from_utf8_lossy(&held).into_owned());
            }
            if let Some(printed) = printed {
                printed.partial.store(0, Ordering::SeqCst);
            }
            return;
        }
        held.extend_from_slice(&chunk[..read]);
        if !take_lines(&mut held, MAX_OUTPUT_CHUNK, record) {
            return;
        }
        if let Some(printed) = printed {
            printed.partial.store(held.len(), Ordering::SeqCst);
        }
        drop(turn);
    }
}

pub(crate) fn stdin_thread(mut stdin: ChildStdin, requests: mpsc::Receiver<ToStdin>) {
    for ToStdin { data, written } in requests {
        let ok = stdin.write_all(&data).and_then(|()| stdin.flush()).is_ok();
        if let Some(written) = written {
            let _ = written.send(ok);
        }
        if !ok {
            break;
        }
    }
    // Dropping the handle closes the pipe.
}
