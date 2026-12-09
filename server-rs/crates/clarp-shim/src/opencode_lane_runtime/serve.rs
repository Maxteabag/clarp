//! Managed `opencode serve` child process, event-stream forwarding, and startup retry handling.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clarp_shim::opencode_lane::spoken;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use serde_json::Value;

use crate::opencode_http::{Client, port};

use super::Input;

/// How long a server asked to end may take before its group is killed.
const END_GRACE: Duration = Duration::from_secs(5);
/// How long a server that ended before it said where it listens is given before it is started
/// once more.
const START_AGAIN_AFTER: Duration = Duration::from_millis(500);
/// How long a server whose output closed before it said where it listens is given to have ended:
/// one that ended is started once more, one still there after saying nothing for the whole wait
/// is not.
const ENDED_LOOK: Duration = Duration::from_millis(250);
/// The most of what a server writes to its error output that is kept, from its end.
const SAID_KEPT: usize = 4096;

/// Hands the server's events to the lane, on a thread of their own, and says when they end,
/// while `active` holds (a session in another folder replaces the subscription, issue 921).
pub(super) fn forward(
    events: Receiver<Value>,
    send: SyncSender<Input>,
    active: Arc<AtomicBool>,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name("opencode-lane-events".into())
        .spawn(move || {
            for event in events {
                if !active.load(Ordering::Acquire) {
                    return;
                }
                if send.send(Input::Event(event)).is_err() {
                    return;
                }
            }
            if active.load(Ordering::Acquire) {
                let _ = send.send(Input::EventsGone);
            }
        })?;
    Ok(())
}

/// A server that ended, or did not say, before it said where it listens; with the last line it
/// wrote to its error output, if any, and whether it had ended by itself.
#[derive(Debug)]
pub(super) struct Unheard {
    pub(super) said: String,
    pub(super) ended: bool,
}

impl std::fmt::Display for Unheard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.said.is_empty() {
            write!(f, "OpenCode did not say where it listens")
        } else {
            write!(f, "OpenCode did not say where it listens: {}", self.said)
        }
    }
}

impl std::error::Error for Unheard {}

/// A server's error output, read to its end on a thread of its own so the server never blocks on
/// it, the last of it kept.
struct Said(Receiver<Vec<u8>>);

impl Said {
    fn read(mut from: impl Read + Send + 'static) -> Self {
        let (send, kept) = mpsc::sync_channel(1);
        let _ = std::thread::Builder::new()
            .name("opencode-lane-said".into())
            .spawn(move || {
                let mut tail = Vec::new();
                let mut chunk = [0u8; 4096];
                while let Ok(n) = from.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    tail.extend_from_slice(&chunk[..n]);
                    if tail.len() > SAID_KEPT {
                        tail.drain(..tail.len() - SAID_KEPT);
                    }
                }
                let _ = send.send(tail);
            });
        Self(kept)
    }

    /// The last line it wrote with words in it, without terminal colours, once it has ended
    /// (waited for a second at most). Empty where there was none.
    fn last(self) -> String {
        let tail = self
            .0
            .recv_timeout(Duration::from_secs(1))
            .unwrap_or_default();
        last_line(&String::from_utf8_lossy(&tail))
    }
}

/// The last line of `text` with words in it, its terminal escapes left out and cut to 300
/// characters.
pub(super) fn last_line(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // An escape sequence: up to and with its final letter.
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            plain.push(c);
        }
    }
    plain
        .lines()
        .map(str::trim)
        .rfind(|line| line.chars().any(char::is_alphanumeric))
        .map(|line| line.chars().take(300).collect())
        .unwrap_or_default()
}

/// The kept server: its process group, its client, and what it said it is.
pub(super) struct Serve {
    pub(super) pid: u32,
    pub(super) client: Client,
    pub(super) version: String,
    /// Says once the process has exited and been reaped.
    gone: Receiver<()>,
    /// Whether the current event-forwarding subscription is still the lane's active one.
    pub(super) events_active: Arc<AtomicBool>,
    ended: bool,
}

impl Serve {
    /// Starts the server in a group of its own, through the shim's `tool-child`, so a lane that
    /// is killed takes its server with it. Warms the agent's directory, opens the event stream,
    /// and refuses a server whose session API Clarp does not read.
    ///
    /// A server that ends before it says where it listens is started once more, a moment later:
    /// two servers opening OpenCode's database at the same moment (the lane's beside its agent's
    /// first turn, which starts a server of its own) can find it locked, and one of them ends
    /// at once (issue 908). What it said on its way out is in the error. One that said nothing
    /// for the whole wait, and was still there, is not started again.
    pub(super) fn start(program: &str, directory: String, send: SyncSender<Input>) -> io::Result<Self> {
        let ended = |error: &io::Error| {
            error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<Unheard>())
                .is_some_and(|unheard| unheard.ended)
        };
        match Self::start_once(program, directory.clone(), send.clone()) {
            Err(error) if ended(&error) => {
                eprintln!("clarp-shim: OpenCode lane: {error}; started once more");
                std::thread::sleep(START_AGAIN_AFTER);
                Self::start_once(program, directory, send)
            }
            started => started,
        }
    }

    fn start_once(program: &str, directory: String, send: SyncSender<Input>) -> io::Result<Self> {
        let mut random = [0u8; 24];
        File::open("/dev/urandom")?.read_exact(&mut random)?;
        let password = STANDARD.encode(random);
        let serve = ["serve", "--hostname", "127.0.0.1", "--port", "0"];
        let mut child = crate::tool_child::command(program)
            .args(serve)
            .env("OPENCODE_SERVER_PASSWORD", &password)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let stdout = child.stdout.take();
        let said = child.stderr.take().map(Said::read);
        let pid = child.id();
        let (reaped, gone) = mpsc::channel();
        let told = send.clone();
        // The lane hears of a server's end only once that server said where it listens: one that
        // ended before is this start's to answer for, and its end must not reach the lane that a
        // server started once more serves (issue 908).
        let heard = Arc::new(AtomicBool::new(false));
        let listened = heard.clone();
        std::thread::Builder::new()
            .name("opencode-lane-serve".into())
            .spawn(move || {
                let _ = child.wait();
                let _ = reaped.send(());
                if listened.load(Ordering::Acquire) {
                    let _ = told.send(Input::ServeGone);
                }
            })?;
        let events_active = Arc::new(AtomicBool::new(true));
        let mut serve = Self {
            pid,
            client: Client::new(0, "", String::new()),
            version: String::new(),
            gone,
            events_active: events_active.clone(),
            ended: false,
        };
        let Some(port) = stdout.and_then(port) else {
            let ended = serve.gone.recv_timeout(ENDED_LOOK).is_ok();
            serve.end();
            let said = said.map(Said::last).unwrap_or_default();
            return Err(io::Error::other(Unheard { said, ended }));
        };
        heard.store(true, Ordering::Release);
        serve.client = Client::new(port, &password, directory);
        let ready = (|| {
            let health = serve.client.get("/global/health", 30)?;
            serve.version = health["version"].as_str().unwrap_or_default().to_owned();
            if !spoken(&serve.version) {
                return Err(format!(
                    "OpenCode {} cannot read Clarp's sessions: the lane needs the 1.x line",
                    serve.version
                )
                .into());
            }
            // The directory's instance (configuration, plugins, MCP servers) is made by the
            // first request that names it: here, not in the first turn.
            serve.client.get("/session", 30)?;
            serve.client.subscribe()
        })();
        let events = match ready {
            Ok(events) => events,
            Err(error) => {
                serve.end();
                return Err(io::Error::other(error.to_string()));
            }
        };
        forward(events, send, events_active)?;
        Ok(serve)
    }

    fn group(&self) -> Pid {
        Pid::from_raw(i32::try_from(self.pid).unwrap_or(i32::MAX))
    }

    /// Ends the server and all it started: asked, then killed, and waited for.
    pub(super) fn end(&mut self) {
        if std::mem::replace(&mut self.ended, true) {
            return;
        }
        let _ = killpg(self.group(), Signal::SIGTERM);
        if matches!(
            self.gone.recv_timeout(END_GRACE),
            Err(RecvTimeoutError::Timeout)
        ) {
            let _ = killpg(self.group(), Signal::SIGKILL);
            let _ = self.gone.recv();
        }
        // What the server started and left in its group (an MCP server) goes with it.
        let _ = killpg(self.group(), Signal::SIGKILL);
    }

    /// The server did not end a turn after its abort: its group is ended where it stands.
    pub(super) fn kill(&mut self) {
        self.ended = true;
        let _ = killpg(self.group(), Signal::SIGKILL);
        let _ = self.gone.recv_timeout(END_GRACE);
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        self.end();
    }
}
