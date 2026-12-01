//! A terminal: a program of this machine on a pseudo-terminal of its own, its keys and its
//! screen carried over a socket.
//!
//! ```text
//!   what the client says in bytes               -> the program's keys
//!   what the program prints                     -> the client, in bytes
//!   a text {"resize":{"cols":C,"rows":R}}       -> the size of the terminal
//! ```
//!
//! The Python Host's `terminal_ws.py`. The program leads a session of its own with the
//! terminal as its own, which a shell and the tools of agents need to be spoken to. When
//! the client is gone, or the program is, the program's group is asked to end, killed if
//! it does not within a second, and the socket is closed as one that ended well.
//!
//! A Host has one terminal of its own (`GET /server-terminal`): a login shell in the home
//! of whoever the Host runs as, for its administrator and for a device of full scope.
//! Nothing a Host starts is given the Host's own secrets, and neither is that shell.
//!
//! And each agent has one (`GET /terminal/<session>`): the agent's own tool, spoken to by
//! hand, taken up on the conversation the agent has with it and started as the agent's
//! turns are (where the agent works, told the agent's name and where its tools find their
//! Host). Two processes on one conversation would spoil it, so while an agent's terminal
//! is open no turn of that agent is started: its launch waits for the terminal to be
//! closed (`agent.rs`). Other agents go on as they do.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::extract::{Path as Named, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use clarp_kernel::python;
use nix::sys::signal::{Signal, kill, killpg};
use nix::unistd::Pid;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};

use crate::agent::TerminalLease;
use crate::edge::{ApiError, App};
use crate::line::{self, ENDED_WELL, Heard, Heartbeat, Line, Socket, Told};

/// How much of what a program printed goes to the client in one message.
const PRINTED_MOST: usize = 64 * 1024;
/// How long a resumable terminal keeps its live PTY after an unexpected disconnect
/// (e.g., iOS lock/wake or Wi-Fi -> 5G switch) before reaping it.
const RECONNECT_GRACE: Duration = Duration::from_secs(60);
/// Maximum bytes buffered from a detached PTY for replay on reconnect.
const REPLAY_BUFFER_BYTES: usize = 64 * 1024;
/// Maximum length of a client-supplied reconnect token.
const RECONNECT_TOKEN_MAX: usize = 128;
/// The size a terminal has until its client says another: its columns and its rows.
const SIZE: (u16, u16) = (80, 24);
/// How long a program is given to end when it is asked to, before it is killed.
const ENDS_WITHIN: Duration = Duration::from_secs(1);
/// An attached direct client can stay quiet as long as it answers control frames.
const HEARTBEAT: Heartbeat = Heartbeat {
    ping_every: Duration::from_secs(20),
    idle: Duration::from_secs(45),
};
/// What a request that asks for no socket is told, by the routes of terminals.
const NO_SOCKET: &str = "upgrade required (websocket)";
/// The shell of a machine that names none.
const USUAL_SHELL: &str = "/bin/sh";

/// What a janitor's terminal is refused with: the words of every control of a chat that
/// names one.
const LOOKED_AT_ONLY: &str = "Janitors are inspection-only. Use their Pause or Configure controls.";
/// Why an agent's terminal is not opened while a turn of the agent runs: the terminal and the
/// turn's tool would both write one conversation (issue #770).
pub(crate) const TURN_RUNS: &str =
    "A turn of this agent is running. Stop it or wait until it ends, then open the terminal.";
/// The stable code of that refusal, in the `X-Clarp-Code` header beside the words, for an app
/// that acts on it rather than showing the words.
const TURN_RUNNING: &str = "agent_turn_running";

/// The refusal of an agent's terminal while a turn of the agent runs (issue #770): 409 and the
/// words in plain text, as the route's other refusals, which the apps show as they come; the
/// code in a header, so no app has to read a new body.
fn turn_running() -> Response {
    let mut refused = line::refused(StatusCode::CONFLICT, TURN_RUNS);
    refused.headers_mut().insert(
        axum::http::HeaderName::from_static("x-clarp-code"),
        axum::http::HeaderValue::from_static(TURN_RUNNING),
    );
    refused
}

/// What runs in a terminal, and where.
struct Program {
    /// What the terminal is called in the Host's journal.
    called: String,
    argv: Vec<String>,
    cwd: PathBuf,
    /// Variables removed from the Host's environment before `env` is applied.
    env_remove: Vec<&'static str>,
    /// What it is told on top of the Host's environment.
    env: Vec<(String, String)>,
    /// The agent whose tool it is, when it is one's: no turn of it is started meanwhile.
    _agent: Option<TerminalLease>,
}

/// A number as Python's `int()` reads a value a client sent: a whole number, the whole
/// part of one that is not, a text of digits. `None`: Python reads no number in it.
fn whole(value: &Value) -> Option<i128> {
    match value {
        Value::Bool(yes) => Some(i128::from(*yes)),
        Value::Number(number) => match (number.as_i64(), number.as_u64()) {
            (Some(whole), _) => Some(i128::from(whole)),
            (None, Some(whole)) => Some(i128::from(whole)),
            // A number with a part after its point: what is before the point.
            (None, None) => number.as_f64().map(|number| number.trunc() as i128),
        },
        Value::String(text) => python::int(text),
        _ => None,
    }
}

/// The size a client asks for in a text it sent, `{"resize": {"cols": C, "rows": R}}`: its
/// columns and its rows. A side it does not name, or names as nothing, is the side a
/// terminal starts with, and a side below one is one. `None`: the text asks for no size,
/// or for one that cannot be read or that no terminal has.
fn resized(text: &str) -> Option<(u16, u16)> {
    let said: Value = serde_json::from_str(text).ok()?;
    let asked = said.get("resize")?.as_object()?;
    let side = |name: &str, usual: u16| -> Option<u16> {
        let wanted = match asked.get(name) {
            Some(named) if python::truthy(named) => whole(named)?,
            _ => i128::from(usual),
        };
        u16::try_from(wanted.max(1)).ok()
    };
    Some((side("cols", SIZE.0)?, side("rows", SIZE.1)?))
}

/// Whether a program can be run, as Python's `shutil.which` finds one: a path that is a
/// file somebody may run, or a name of such a file on the path.
fn runnable(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let runs = |file: &Path| {
        let found = std::fs::metadata(file);
        found.is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return runs(Path::new(program));
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|dir| runs(&dir.join(program)))
}

/// Starts the program on a terminal of its own. `None`: it could not be started.
fn started(program: &Program) -> Option<(pty_process::Pty, tokio::process::Child)> {
    let (terminal, programs_end) = pty_process::open().ok()?;
    terminal
        .resize(pty_process::Size::new(SIZE.1, SIZE.0))
        .ok()?;
    let (name, said) = program.argv.split_first()?;
    let mut command = crate::child::terminal(name)
        .args(said)
        .current_dir(&program.cwd)
        .env("TERM", "xterm-256color")
        .kill_on_drop(true);
    // A machine that names no language is one where a terminal speaks UTF-8.
    if std::env::var_os("LANG").is_none() {
        command = command.env("LANG", "en_US.UTF-8");
    }
    for name in &program.env_remove {
        command = command.env_remove(name);
    }
    for (name, value) in &program.env {
        command = command.env(name, value);
    }
    let child = command.spawn(programs_end).ok()?;
    Some((terminal, child))
}

/// Ends a program and what it started in its group: asked to, and killed when it has not
/// ended in time. A shell that is spoken to does not end for the asking.
async fn ended(child: &mut tokio::process::Child) {
    // No number: it has ended, and was seen to.
    let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) else {
        return;
    };
    // The program leads its session, so its group has its own number.
    let group = Pid::from_raw(pid);
    if killpg(group, Signal::SIGTERM).is_err() {
        let _ = kill(group, Signal::SIGTERM);
    }
    if tokio::time::timeout(ENDS_WITHIN, child.wait())
        .await
        .is_err()
    {
        let _ = killpg(group, Signal::SIGKILL);
        let _ = child.wait().await;
    }
}

/// Serves one terminal on a socket, from the program's start to its end.
async fn serve(mut line: Line, program: Program) {
    let called = &program.called;
    let Some((terminal, mut child)) = started(&program) else {
        eprintln!("clarp-host: the terminal {called} could not be started");
        line.tell(Told::Close(ENDED_WELL, String::new())).await;
        return;
    };
    let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
    eprintln!(
        "clarp-host: the terminal {called} started ({}) terminalStart",
        program.argv.first().map_or("", String::as_str)
    );
    let (mut screen, mut keys) = terminal.into_split();

    // What the program prints goes to the client as it comes, until the program is gone:
    // the terminal ends, or says, as Linux does, that nobody is at its other end.
    let teller = line.teller();
    let prints = async {
        let mut printed = vec![0u8; PRINTED_MOST];
        loop {
            let count = match screen.read(&mut printed).await {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            let told = Told::Bytes(printed[..count].to_vec());
            if teller.send(told).await.is_err() {
                break;
            }
        }
    };
    // What the client types goes to the program, and a size it asks for is set, in the
    // order it did both.
    let hears = async {
        while let Some(heard) = line.heard().await {
            match heard {
                Heard::Bytes(typed) => {
                    // A program that takes its keys slowly is waited for, but not when
                    // its client is gone meanwhile; what a client typed before it went is
                    // typed where the program takes it. What the client types while the
                    // program is slow waits on its line, as far as a line holds it.
                    let taken = tokio::select! {
                        biased;
                        written = keys.write_all(&typed) => written.is_ok(),
                        () = line.gone() => false,
                    };
                    if !taken {
                        break;
                    }
                }
                // A text that asks for no size is passed over.
                Heard::Text(text) => {
                    let Some((columns, rows)) = resized(&text) else {
                        continue;
                    };
                    let _ = keys.resize(pty_process::Size::new(rows, columns));
                    // The program is told that its terminal changed, whatever the
                    // terminal tells the group in front.
                    if let Some(pid) = pid {
                        let _ = kill(Pid::from_raw(pid), Signal::SIGWINCH);
                    }
                }
            }
        }
    };
    // The terminal is served until the program is gone or takes no keys any more, or
    // its client is gone.
    tokio::select! {
        () = prints => {}
        () = hears => {}
    }
    // The program is ended while its terminal is still there, as the Python Host ends it:
    // a terminal that went first would end it at once, and not for the asking.
    ended(&mut child).await;
    drop((screen, keys));
    line.tell(Told::Close(ENDED_WELL, String::new())).await;
    eprintln!("clarp-host: the terminal {called} closed terminalClose");
}

/// Key scoping a resumable terminal session to its route/agent and reconnect token.
type SessionKey = (String, String);

struct Attach {
    line: Line,
    _done: oneshot::Sender<()>,
}

/// Active resumable terminal sessions keyed by `(scope, reconnect_token)`.
pub struct Registry {
    sessions: Mutex<HashMap<SessionKey, mpsc::Sender<Attach>>>,
    shutdown: watch::Sender<bool>,
    grace: Duration,
}

impl Default for Registry {
    fn default() -> Self {
        Self::with_grace(RECONNECT_GRACE)
    }
}

impl Registry {
    pub fn with_grace(grace: Duration) -> Self {
        let (shutdown, _) = watch::channel(false);
        Self {
            sessions: Mutex::new(HashMap::new()),
            shutdown,
            grace,
        }
    }

    /// Look up a live resumable terminal session by `(scope, token)`.
    fn lookup(&self, key: &SessionKey) -> Option<mpsc::Sender<Attach>> {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let tx = sessions.get(key)?;
        if tx.is_closed() {
            sessions.remove(key);
            return None;
        }
        Some(tx.clone())
    }

    fn insert(&self, key: SessionKey, tx: mpsc::Sender<Attach>) {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.insert(key, tx);
    }

    fn remove_if_same(&self, key: &SessionKey, own: &mpsc::Sender<Attach>) {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if sessions.get(key).is_some_and(|tx| tx.same_channel(own)) {
            sessions.remove(key);
        }
    }

    fn subscribe_shutdown(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// End every detached or resumable terminal immediately on Host shutdown.
    pub fn shutdown(&self) {
        let _ = self.shutdown.send(true);
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.clear();
    }
}

/// Extract an optional validated reconnect token from `?reconnect=<token>` or
/// `X-Clarp-Terminal-Reconnect`.
fn reconnect_token(query: &HashMap<String, String>, headers: &HeaderMap) -> Option<String> {
    let raw = query
        .get("reconnect")
        .map(String::as_str)
        .or_else(|| {
            headers
                .get("x-clarp-terminal-reconnect")
                .and_then(|v| v.to_str().ok())
        })
        .map(str::trim)?;
    if raw.is_empty()
        || raw.len() > RECONNECT_TOKEN_MAX
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(raw.to_owned())
}

/// Whether a text frame explicitly asks to end a resumable terminal immediately.
fn explicit_close(text: &str) -> bool {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("close").and_then(Value::as_bool))
        .unwrap_or(false)
}

fn push_replay(buffer: &mut VecDeque<u8>, bytes: &[u8]) {
    if bytes.len() >= REPLAY_BUFFER_BYTES {
        buffer.clear();
        buffer.extend(&bytes[bytes.len() - REPLAY_BUFFER_BYTES..]);
        return;
    }
    let overflow = (buffer.len() + bytes.len()).saturating_sub(REPLAY_BUFFER_BYTES);
    if overflow > 0 {
        buffer.drain(..overflow);
    }
    buffer.extend(bytes);
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    loop {
        if shutdown.changed().await.is_err() || *shutdown.borrow() {
            return;
        }
    }
}

/// Reattach an incoming socket to an already-live resumable terminal session.
async fn reattach(line: Line, tx: mpsc::Sender<Attach>) {
    let (done_tx, done_rx) = oneshot::channel();
    if tx
        .send(Attach {
            line,
            _done: done_tx,
        })
        .await
        .is_err()
    {
        return;
    }
    let _ = done_rx.await;
}

/// Start a new resumable terminal owned by a background task so transient disconnects keep
/// the PTY alive across the grace window.
async fn serve_resumable(registry: Arc<Registry>, key: SessionKey, line: Line, program: Program) {
    // Handle a simultaneous race where another socket registered the same key while we
    // prepared the program.
    if let Some(existing) = registry.lookup(&key) {
        drop(program);
        reattach(line, existing).await;
        return;
    }
    let (attach_tx, attach_rx) = mpsc::channel(4);
    let (done_tx, done_rx) = oneshot::channel();
    registry.insert(key.clone(), attach_tx.clone());
    tokio::spawn(run_resumable(
        registry,
        key,
        program,
        Attach {
            line,
            _done: done_tx,
        },
        attach_rx,
        attach_tx,
    ));
    let _ = done_rx.await;
}

async fn run_resumable(
    registry: Arc<Registry>,
    key: SessionKey,
    program: Program,
    initial: Attach,
    mut attach_rx: mpsc::Receiver<Attach>,
    own_tx: mpsc::Sender<Attach>,
) {
    let called = program.called.clone();
    let Some((terminal, mut child)) = started(&program) else {
        eprintln!("clarp-host: the terminal {called} could not be started");
        registry.remove_if_same(&key, &own_tx);
        initial
            .line
            .tell(Told::Close(ENDED_WELL, String::new()))
            .await;
        return;
    };
    let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
    eprintln!(
        "clarp-host: the terminal {called} started ({}) terminalStart",
        program.argv.first().map_or("", String::as_str)
    );
    let (mut screen, mut keys) = terminal.into_split();
    let mut buffer: VecDeque<u8> = VecDeque::new();
    let mut shutdown = registry.subscribe_shutdown();
    let mut attached: Option<Attach> = Some(initial);
    let mut printed = vec![0u8; PRINTED_MOST];

    'session: loop {
        if let Some(mut active) = attached.take() {
            // Replay any bytes produced while detached before resuming live streaming.
            while !buffer.is_empty() {
                let take = buffer.len().min(PRINTED_MOST);
                let chunk: Vec<u8> = buffer.drain(..take).collect();
                let sent = tokio::select! {
                    biased;
                    () = wait_shutdown(&mut shutdown) => {
                        let _ = active.line.tell(Told::Close(ENDED_WELL, String::new())).await;
                        break 'session;
                    }
                    next = attach_rx.recv() => {
                        if let Some(next) = next {
                            // Put unsent bytes back at the front for the newer client.
                            for byte in chunk.into_iter().rev() {
                                buffer.push_front(byte);
                            }
                            let _ = active.line.tell(Told::Close(ENDED_WELL, "reattached".into())).await;
                            drop(active);
                            attached = Some(next);
                            continue 'session;
                        }
                        break 'session;
                    }
                    ok = active.line.tell(Told::Bytes(chunk.clone())) => ok,
                };
                if !sent {
                    for byte in chunk.into_iter().rev() {
                        buffer.push_front(byte);
                    }
                    if active.line.closed_cleanly() {
                        break 'session;
                    }
                    drop(active);
                    continue 'session;
                }
            }

            loop {
                tokio::select! {
                    biased;
                    () = wait_shutdown(&mut shutdown) => {
                        let _ = active.line.tell(Told::Close(ENDED_WELL, String::new())).await;
                        break 'session;
                    }
                    next = attach_rx.recv() => {
                        if let Some(next) = next {
                            let _ = active.line.tell(Told::Close(ENDED_WELL, "reattached".into())).await;
                            drop(active);
                            attached = Some(next);
                            continue 'session;
                        }
                        break 'session;
                    }
                    read = screen.read(&mut printed) => {
                        let count = match read {
                            Ok(0) | Err(_) => {
                                let _ = active.line.tell(Told::Close(ENDED_WELL, String::new())).await;
                                break 'session;
                            }
                            Ok(count) => count,
                        };
                        let chunk = printed[..count].to_vec();
                        let sent = tokio::select! {
                            biased;
                            () = wait_shutdown(&mut shutdown) => {
                                let _ = active.line.tell(Told::Close(ENDED_WELL, String::new())).await;
                                break 'session;
                            }
                            next = attach_rx.recv() => {
                                if let Some(next) = next {
                                    push_replay(&mut buffer, &chunk);
                                    let _ = active.line.tell(Told::Close(ENDED_WELL, "reattached".into())).await;
                                    drop(active);
                                    attached = Some(next);
                                    continue 'session;
                                }
                                break 'session;
                            }
                            ok = active.line.tell(Told::Bytes(chunk.clone())) => ok,
                        };
                        if !sent {
                            push_replay(&mut buffer, &chunk);
                            if active.line.closed_cleanly() {
                                break 'session;
                            }
                            drop(active);
                            break;
                        }
                    }
                    heard = active.line.heard() => {
                        match heard {
                            Some(Heard::Bytes(typed)) => {
                                let written = tokio::select! {
                                    biased;
                                    () = wait_shutdown(&mut shutdown) => {
                                        let _ = active.line.tell(Told::Close(ENDED_WELL, String::new())).await;
                                        break 'session;
                                    }
                                    res = keys.write_all(&typed) => Some(res.is_ok()),
                                    () = active.line.gone() => None,
                                };
                                match written {
                                    Some(true) => {}
                                    Some(false) => {
                                        let _ = active.line.tell(Told::Close(ENDED_WELL, String::new())).await;
                                        break 'session;
                                    }
                                    None => {
                                        if active.line.closed_cleanly() {
                                            break 'session;
                                        }
                                        drop(active);
                                        break;
                                    }
                                }
                            }
                            Some(Heard::Text(text)) => {
                                if explicit_close(&text) {
                                    let _ = active.line.tell(Told::Close(ENDED_WELL, String::new())).await;
                                    break 'session;
                                }
                                let Some((columns, rows)) = resized(&text) else {
                                    continue;
                                };
                                let _ = keys.resize(pty_process::Size::new(rows, columns));
                                if let Some(pid) = pid {
                                    let _ = kill(Pid::from_raw(pid), Signal::SIGWINCH);
                                }
                            }
                            None => {
                                if active.line.closed_cleanly() {
                                    break 'session;
                                }
                                drop(active);
                                break;
                            }
                        }
                    }
                }
            }
        } else {
            // Detached: keep the PTY alive for `registry.grace` and drain output into the
            // bounded replay buffer so the child never stalls while awaiting reconnect.
            let deadline = tokio::time::Instant::now() + registry.grace;
            loop {
                tokio::select! {
                    biased;
                    () = wait_shutdown(&mut shutdown) => break 'session,
                    incoming = attach_rx.recv() => match incoming {
                        Some(next) => {
                            attached = Some(next);
                            continue 'session;
                        }
                        None => break 'session,
                    },
                    () = tokio::time::sleep_until(deadline) => break 'session,
                    read = screen.read(&mut printed) => match read {
                        Ok(0) | Err(_) => break 'session,
                        Ok(count) => push_replay(&mut buffer, &printed[..count]),
                    },
                }
            }
        }
    }

    registry.remove_if_same(&key, &own_tx);
    ended(&mut child).await;
    drop((screen, keys, program));
    eprintln!("clarp-host: the terminal {called} closed terminalClose");
}

/// `GET /server-terminal`: a login shell in the home of whoever the Host runs as.
async fn of_the_host(
    State(app): State<App>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    socket: Socket,
) -> Response {
    // A Host without a token is open to whoever is on its machine, and nobody there has
    // said who they are: no shell is opened for that.
    if app.config.auth_token.is_empty() {
        let why = "Server terminal requires authenticated full-device access";
        return ApiError::new(StatusCode::UNAUTHORIZED, why).into_response();
    }
    if !socket.asked() {
        return line::refused(StatusCode::UPGRADE_REQUIRED, NO_SOCKET);
    }
    let reconnect = reconnect_token(&query, &headers);
    if let Some(ref token) = reconnect {
        let key = ("server-home".to_string(), token.clone());
        if let Some(existing) = app.terminals.lookup(&key) {
            return socket
                .with_heartbeat(HEARTBEAT)
                .open(move |line| reattach(line, existing));
        }
    }
    let named = std::env::var("SHELL").ok();
    let shell = named
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| USUAL_SHELL.to_string());
    if !runnable(&shell) {
        let why = "server shell unavailable";
        return line::refused(StatusCode::INTERNAL_SERVER_ERROR, why);
    }
    let program = Program {
        called: "server-home".to_string(),
        argv: vec![shell, "-l".to_string()],
        cwd: crate::config::home(),
        env_remove: Vec::new(),
        env: Vec::new(),
        _agent: None,
    };
    if let Some(token) = reconnect {
        let registry = app.terminals.clone();
        let key = ("server-home".to_string(), token);
        return socket
            .with_heartbeat(HEARTBEAT)
            .open(move |line| serve_resumable(registry, key, line, program));
    }
    socket
        .with_heartbeat(HEARTBEAT)
        .open(move |line| serve(line, program))
}

/// What an agent's tool is started as in a terminal: its program on this machine, and
/// what the Python Host starts that tool with. `Err`: the tool has no terminal (501), in
/// that Host's words, or is not on this machine (500).
fn command_of(tool: &str, tool_session: &str) -> Result<Vec<String>, (StatusCode, String)> {
    let started_with = clarp_kernel::socket::terminal_of(tool, tool_session)
        .map_err(|none| (StatusCode::NOT_IMPLEMENTED, none))?;
    // A tool this Host does not run has no terminal here, whatever it has elsewhere.
    let Some(program) = clarp_backend::program(tool) else {
        let none = format!("no interactive terminal for the {tool} backend");
        return Err((StatusCode::NOT_IMPLEMENTED, none));
    };
    if !runnable(&program) {
        let none = format!("{program} not on PATH");
        return Err((StatusCode::INTERNAL_SERVER_ERROR, none));
    }
    Ok(std::iter::once(program).chain(started_with).collect())
}

/// `GET /terminal/<session>`: the agent's own tool in a terminal, taken up on the
/// conversation the agent has with it.
async fn of_an_agent(
    State(app): State<App>,
    Named(named): Named<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    socket: Socket,
) -> Response {
    if !socket.asked() {
        return line::refused(StatusCode::UPGRADE_REQUIRED, NO_SOCKET);
    }
    let session = named.trim_matches('/');
    let Some(member) = app.anyone(session) else {
        return line::refused(StatusCode::NOT_FOUND, "no such agent");
    };
    if member.record.is_janitor {
        return line::refused(StatusCode::FORBIDDEN, LOOKED_AT_ONLY);
    }
    let reconnect = reconnect_token(&query, &headers);
    let scope = format!("agent:{}", member.record.agent_id);
    if let Some(ref token) = reconnect {
        let key = (scope.clone(), token.clone());
        if let Some(existing) = app.terminals.lookup(&key) {
            return socket
                .with_heartbeat(HEARTBEAT)
                .open(move |line| reattach(line, existing));
        }
    }
    let tool = member.record.backend.as_str();
    let facts = match member.agent.terminal_facts().await {
        Ok(facts) => facts,
        Err(why) if why.1.is_some() => return crate::edge::ApiError::from(why).into_response(),
        Err(_) => {
            return line::refused(StatusCode::SERVICE_UNAVAILABLE, "the agent cannot be asked");
        }
    };
    let mut argv = match command_of(tool, facts.tool_session.as_deref().unwrap_or("")) {
        Ok(argv) => argv,
        Err((status, none)) => return line::refused(status, &none),
    };
    let mut env = facts.env;
    let mut env_remove = Vec::new();
    // An agent bound to a model provider of its own is spoken to by hand in its own home and
    // on its provider, as its turns are, or not at all.
    let binding = member.record.binding();
    if let Err(why) = crate::fleet::admitted(&binding) {
        return line::refused(StatusCode::CONFLICT, &why);
    }
    match &binding {
        Ok(Some(crate::fleet::AgentBinding::Codex(own))) => {
            let provider = serde_json::Value::String(own.provider.clone());
            argv.splice(
                1..1,
                ["-c".to_string(), format!("model_provider={provider}")],
            );
            env.push((
                clarp_backend::codex::CODEX_HOME.to_string(),
                own.home.display().to_string(),
            ));
        }
        Ok(Some(crate::fleet::AgentBinding::Agy(own))) => {
            let over_ssh = std::env::var_os("SSH_CONNECTION").is_some();
            let given = match own.child_env(None, over_ssh) {
                Ok(given) => given,
                Err(why) => return line::refused(StatusCode::CONFLICT, &why),
            };
            argv.splice(1..1, given.args);
            env_remove = given.removed;
            for (k, v) in given.set {
                env.push((k.to_string(), v));
            }
        }
        Ok(None) | Err(_) => {}
    }
    // Where the agent works, when that is still there: else the home, as for the Host's
    // own terminal.
    let cwd = if facts.cwd.is_dir() {
        facts.cwd
    } else {
        crate::config::home()
    };
    let lease = match member.agent.open_terminal().await {
        Ok(lease) => lease,
        Err(why) if matches!(why.1, Some(clarp_kernel::agent::Refusal::AtWork)) => {
            return turn_running();
        }
        Err(why) => return ApiError::from(why).into_response(),
    };
    // With the terminal open no turn of the agent's starts; an idle lane leaves first, so the
    // tool here is the conversation's one writer (issue 761). A lane that runs work of its own
    // (a goal's turn the tool started by itself) stays, and the terminal is refused as during
    // any turn (issue #770): the lease goes, and what waited for it goes on.
    let (run_dir, agent_id) = (facts.run_dir, member.record.agent_id.clone());
    let made_way =
        tokio::task::spawn_blocking(move || crate::lane::make_way_if_idle(&run_dir, &agent_id))
            .await
            .unwrap_or(false);
    if !made_way {
        drop(lease);
        return turn_running();
    }
    let program = Program {
        called: session.to_string(),
        argv,
        cwd,
        env_remove,
        env,
        _agent: Some(lease),
    };
    if let Some(token) = reconnect {
        let registry = app.terminals.clone();
        let key = (scope, token);
        return socket
            .with_heartbeat(HEARTBEAT)
            .open(move |line| serve_resumable(registry, key, line, program));
    }
    socket
        .with_heartbeat(HEARTBEAT)
        .open(move |line| serve(line, program))
}

pub fn routes() -> Router<App> {
    Router::new()
        .route("/server-terminal", get(of_the_host))
        .route("/terminal/{*named}", get(of_an_agent))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[tokio::test]
    async fn a_terminal_pings_and_reaps_its_pty_after_the_client_goes_silent() {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message;

        let heartbeat = Heartbeat {
            ping_every: Duration::from_millis(50),
            idle: Duration::from_millis(600),
        };
        let ended = std::sync::Arc::new(tokio::sync::Notify::new());
        let serving = ended.clone();
        let router = Router::new().route(
            "/terminal",
            get(move |socket: Socket| async move {
                socket
                    .with_heartbeat(heartbeat)
                    .open(move |line| async move {
                        serve(
                            line,
                            Program {
                                called: "test".into(),
                                argv: vec![
                                    "/bin/sh".into(),
                                    "-c".into(),
                                    "printf '%s\n' \"$$\"; exec sleep 60".into(),
                                ],
                                cwd: std::env::temp_dir(),
                                env_remove: Vec::new(),
                                env: Vec::new(),
                                _agent: None,
                            },
                        )
                        .await;
                        serving.notify_one();
                    })
            }),
        );
        let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = door.local_addr().unwrap();
        let host = tokio::spawn(async move { axum::serve(door, router).await.unwrap() });
        let (mut client, _) = tokio_tungstenite::connect_async(format!("ws://{address}/terminal"))
            .await
            .unwrap();

        let mut printed = Vec::new();
        let mut pinged = false;
        let active_for = heartbeat.idle + heartbeat.ping_every;
        let observing = async {
            loop {
                match client.next().await.unwrap().unwrap() {
                    Message::Ping(_) => pinged = true,
                    Message::Binary(bytes) => printed.extend_from_slice(&bytes),
                    other => panic!("terminal ended while the client answered pings: {other:?}"),
                }
            }
        };
        assert!(tokio::time::timeout(active_for, observing).await.is_err());
        assert!(pinged, "the terminal should probe the WebSocket");
        let pid: u32 = std::str::from_utf8(&printed)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let stamp = crate::process::start_token(pid);
        assert!(crate::process::is_alive(pid, &stamp));

        // Leave the TCP connection open without polling messages or answering pings.
        tokio::time::timeout(Duration::from_secs(4), ended.notified())
            .await
            .unwrap();
        assert!(
            !crate::process::is_alive(pid, &stamp),
            "the PTY child was reaped"
        );
        drop(client);
        host.abort();
    }

    #[test]
    fn a_tool_this_host_does_not_run_has_no_terminal_here() {
        assert!(clarp_backend::program("muse").is_some());
        assert_eq!(
            clarp_kernel::socket::terminal_of("muse", "abc").unwrap(),
            ["--yolo", "resume", "abc"]
        );
        assert!(clarp_backend::program("opencode").is_some());
        assert_eq!(
            clarp_kernel::socket::terminal_of("opencode", "").unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            clarp_kernel::socket::terminal_of("opencode", "ses_1").unwrap(),
            ["--session", "ses_1"]
        );
        assert_eq!(
            clarp_kernel::socket::terminal_of("deepseek", "ses_2").unwrap(),
            ["--session", "ses_2"]
        );
        let none = (
            StatusCode::NOT_IMPLEMENTED,
            "no interactive terminal for the scripted backend".to_string(),
        );
        assert_eq!(command_of("scripted", "a-session"), Err(none));
    }

    #[tokio::test]
    async fn a_resumable_terminal_survives_unexpected_disconnect_and_replays_buffered_output() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let registry = Arc::new(Registry::with_grace(Duration::from_secs(5)));
        let reg = registry.clone();
        let router = Router::new().route(
            "/terminal",
            get(
                move |Query(query): Query<HashMap<String, String>>,
                      headers: HeaderMap,
                      socket: Socket| {
                    let reg = reg.clone();
                    async move {
                        let token = reconnect_token(&query, &headers).unwrap();
                        let key = ("test".to_string(), token);
                        if let Some(existing) = reg.lookup(&key) {
                            return socket.open(move |line| reattach(line, existing));
                        }
                        let program = Program {
                            called: "resumable-test".into(),
                            argv: vec![
                                "/bin/sh".into(),
                                "-c".into(),
                                "printf 'PID=%s\\n' \"$$\"; \
                                 while IFS= read -r line; do \
                                   case \"$line\" in \
                                     delay) (sleep 0.2; printf 'WHILE_DETACHED\\n') & ;; \
                                     ping) printf 'PONG_PID=%s\\n' \"$$\" ;; \
                                     bye) exit 0 ;; \
                                   esac; \
                                 done"
                                    .into(),
                            ],
                            cwd: std::env::temp_dir(),
                            env_remove: Vec::new(),
                            env: Vec::new(),
                            _agent: None,
                        };
                        socket.open(move |line| serve_resumable(reg, key, line, program))
                    }
                },
            ),
        );
        let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = door.local_addr().unwrap();
        let host = tokio::spawn(async move { axum::serve(door, router).await.unwrap() });
        let url = format!("ws://{address}/terminal?reconnect=tok_1");

        async fn read_until(
            client: &mut tokio_tungstenite::WebSocketStream<
                tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
            >,
            needle: &str,
        ) -> String {
            let mut buf = String::new();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !buf.contains(needle) {
                    match client.next().await.unwrap().unwrap() {
                        Message::Binary(b) => buf.push_str(&String::from_utf8_lossy(&b)),
                        Message::Ping(_) | Message::Pong(_) => {}
                        other => panic!("unexpected frame waiting for {needle}: {other:?}"),
                    }
                }
            })
            .await
            .expect("timed out waiting for output");
            buf
        }

        let (mut first, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let banner = read_until(&mut first, "PID=").await;
        let pid: u32 = banner
            .split("PID=")
            .nth(1)
            .unwrap()
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap();
        let stamp = crate::process::start_token(pid);
        assert!(crate::process::is_alive(pid, &stamp));

        // Ask the shell to print something after 200ms, then drop the TCP socket abruptly.
        first
            .send(Message::Binary(b"delay\n".to_vec().into()))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(first);

        // Wait until the delayed output was produced while detached; PTY must still be alive.
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert!(
            crate::process::is_alive(pid, &stamp),
            "PTY must remain alive during reconnect grace window"
        );

        // Reconnect with the same token: receives buffered output and talks to the same PID!
        let (mut second, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
        let replayed = read_until(&mut second, "WHILE_DETACHED").await;
        assert!(replayed.contains("WHILE_DETACHED"), "{replayed}");
        second
            .send(Message::Binary(b"ping\n".to_vec().into()))
            .await
            .unwrap();
        let pong = read_until(&mut second, &format!("PONG_PID={pid}")).await;
        assert!(pong.contains(&format!("PONG_PID={pid}")), "{pong}");

        // Explicit clean close terminates the PTY immediately instead of waiting for grace.
        second.close(None).await.unwrap();
        let dead = tokio::time::timeout(Duration::from_secs(2), async {
            while crate::process::is_alive(pid, &stamp) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(dead.is_ok(), "clean close must reap the PTY immediately");
        host.abort();
    }

    #[tokio::test]
    async fn a_resumable_terminal_reaps_its_pty_when_grace_expires() {
        use futures_util::StreamExt;
        use tokio_tungstenite::tungstenite::Message;

        let registry = Arc::new(Registry::with_grace(Duration::from_millis(250)));
        let reg = registry.clone();
        let router = Router::new().route(
            "/terminal",
            get(
                move |Query(query): Query<HashMap<String, String>>,
                      headers: HeaderMap,
                      socket: Socket| {
                    let reg = reg.clone();
                    async move {
                        let token = reconnect_token(&query, &headers).unwrap();
                        let key = ("expire".to_string(), token);
                        let program = Program {
                            called: "expire-test".into(),
                            argv: vec![
                                "/bin/sh".into(),
                                "-c".into(),
                                "printf 'PID=%s\\n' \"$$\"; exec sleep 60".into(),
                            ],
                            cwd: std::env::temp_dir(),
                            env_remove: Vec::new(),
                            env: Vec::new(),
                            _agent: None,
                        };
                        socket.open(move |line| serve_resumable(reg, key, line, program))
                    }
                },
            ),
        );
        let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = door.local_addr().unwrap();
        let host = tokio::spawn(async move { axum::serve(door, router).await.unwrap() });
        let (mut client, _) =
            tokio_tungstenite::connect_async(format!("ws://{address}/terminal?reconnect=tok_2"))
                .await
                .unwrap();

        let mut banner = String::new();
        while !banner.contains('\n') {
            if let Message::Binary(b) = client.next().await.unwrap().unwrap() {
                banner.push_str(&String::from_utf8_lossy(&b));
            }
        }
        let pid: u32 = banner.trim().strip_prefix("PID=").unwrap().parse().unwrap();
        let stamp = crate::process::start_token(pid);
        assert!(crate::process::is_alive(pid, &stamp));

        drop(client);
        // Alive briefly during grace, then reaped once grace expires.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(crate::process::is_alive(pid, &stamp));
        let reaped = tokio::time::timeout(Duration::from_secs(3), async {
            while crate::process::is_alive(pid, &stamp) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert!(reaped.is_ok(), "PTY must be reaped after grace expiry");
        host.abort();
    }

    #[test]
    fn a_size_is_read_as_the_python_host_reads_one_and_what_is_none_is_passed_over() {
        // Columns and rows, each by its name.
        assert_eq!(
            resized(r#"{"resize":{"cols":132,"rows":43}}"#),
            Some((132, 43))
        );
        assert_eq!(
            resized(r#"{"resize":{"rows":43,"cols":132},"x":1}"#),
            Some((132, 43))
        );
        // A side that is not named, or named as nothing, is the side a terminal starts with.
        assert_eq!(resized(r#"{"resize":{}}"#), Some((80, 24)));
        assert_eq!(resized(r#"{"resize":{"cols":100}}"#), Some((100, 24)));
        assert_eq!(resized(r#"{"resize":{"rows":50}}"#), Some((80, 50)));
        for nothing in ["0", "null", "\"\"", "false", "[]", "{}", "0.0"] {
            let said = format!(r#"{{"resize":{{"cols":{nothing},"rows":{nothing}}}}}"#);
            assert_eq!(resized(&said), Some((80, 24)), "{said}");
        }
        // A number as Python's int() reads it: the whole part, a text of digits, a true.
        assert_eq!(
            resized(r#"{"resize":{"cols":100.9,"rows":30.2}}"#),
            Some((100, 30))
        );
        assert_eq!(
            resized(r#"{"resize":{"cols":" 90 ","rows":"1_0"}}"#),
            Some((90, 10))
        );
        assert_eq!(
            resized(r#"{"resize":{"cols":true,"rows":true}}"#),
            Some((1, 1))
        );
        // A side below one is one; the largest a terminal has is taken.
        assert_eq!(
            resized(r#"{"resize":{"cols":-5,"rows":-0.5}}"#),
            Some((1, 1))
        );
        assert_eq!(
            resized(r#"{"resize":{"cols":65535,"rows":65535}}"#),
            Some((65535, 65535))
        );
        // What no terminal has, and what is no number, asks for nothing.
        assert_eq!(resized(r#"{"resize":{"cols":65536,"rows":24}}"#), None);
        assert_eq!(resized(r#"{"resize":{"cols":80,"rows":65536}}"#), None);
        assert_eq!(resized(r#"{"resize":{"cols":1e30,"rows":24}}"#), None);
        assert_eq!(resized(r#"{"resize":{"cols":"wide","rows":24}}"#), None);
        assert_eq!(resized(r#"{"resize":{"cols":80,"rows":"12.5"}}"#), None);
        assert_eq!(resized(r#"{"resize":{"cols":[80],"rows":24}}"#), None);
        assert_eq!(resized(r#"{"resize":{"cols":80,"rows":{"n":24}}}"#), None);
        // And what is no asking for a size at all.
        for other in [
            "",
            "{}",
            "not json",
            "[1,2]",
            "7",
            r#""resize""#,
            r#"{"resize":null}"#,
            r#"{"resize":[80,24]}"#,
            r#"{"resize":"80x24"}"#,
            r#"{"size":{"cols":80,"rows":24}}"#,
        ] {
            assert_eq!(resized(other), None, "{other}");
        }
    }
}
