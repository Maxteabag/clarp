//! Starting shims, following them, and telling them to stop.
//!
//! A shim is started by this process and is not this process's: it gets a session of its own,
//! and under systemd a scope of its own, so that stopping or restarting the Host leaves it and
//! its tool running. Everything here blocks, and runs on a thread that belongs to one turn.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use clarp_actor::ShimOrder;
use clarp_kernel::steering::REPLAY_USER_MESSAGES;
use clarp_kernel::turn::TurnId;
use clarp_shim::{EXIT_NOT_STARTED, EXIT_TURN_TAKEN, Reply, Request};

use crate::ids;

/// After a hint, how long further hints are collected before the agent is told again. A tool
/// that prints fast is read in strides, not line by line.
const STRIDE: Duration = Duration::from_millis(25);

/// How long a shim is given to answer a request to stop its tool.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// How a shim is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launcher {
    /// As a process of its own session. Enough wherever nothing kills by control group.
    Direct { shim: PathBuf },
    /// In a systemd scope of its own, so that restarting the Host's unit does not reach it.
    SystemdScope { shim: PathBuf },
}

/// What became of a launch.
#[derive(Debug)]
pub enum Launched {
    /// The shim has the turn and its tool is up. The child is kept only to be reaped.
    Ready(Child),
    /// Another shim has this turn. It is the one to follow.
    TurnTaken,
    /// The shim has the turn and could not start the tool. The spool says why.
    SaidWhy,
    /// No shim has the turn.
    Failed(String),
    NoShim(String),
    /// The turn was stopped before its shim was started: nothing was started for it.
    Stopped,
}

/// What a turn's thread tells the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Told {
    /// The turn's spool may have grown.
    SpoolChanged,
    /// Nothing answers at the turn's shim any more.
    Gone,
    /// No shim could be started for the turn.
    Failed(String),
    /// No shim could be started for a call's opening, in this many tries each a growing pause
    /// apart: the turn ends, and its caller is told why (issue 769).
    OpeningGaveUp { tries: u32, reason: String },
}

impl Launcher {
    /// The launcher with this name in configuration.
    pub fn by_name(name: &str, shim: PathBuf) -> Option<Self> {
        match name {
            "direct" => Some(Self::Direct { shim }),
            "systemd" => Some(Self::SystemdScope { shim }),
            _ => None,
        }
    }

    /// The CLI combines this invocation's hook with its usual settings.
    /// Omit it when the configured executable has no usable absolute name.
    pub fn claude_settings(&self, agent: &str) -> Option<String> {
        let (Self::Direct { shim } | Self::SystemdScope { shim }) = self;
        let path = if shim.components().count() == 1 && shim.is_relative() {
            std::env::split_paths(&std::env::var_os("PATH")?)
                .map(|p| p.join(shim))
                .find(|p| p.is_file())?
        } else {
            shim.clone()
        };
        let absolute = std::fs::canonicalize(path).ok()?;
        let command = format!(
            "{} claude-background-hook {}",
            clarp_kernel::python::shell_quote(absolute.to_str()?),
            clarp_kernel::python::shell_quote(agent)
        );
        Some(serde_json::json!({"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":command,"timeout":3}]}]}}).to_string())
    }

    /// The shim this launcher starts.
    pub(crate) fn shim(&self) -> &Path {
        match self {
            Self::Direct { shim } | Self::SystemdScope { shim } => shim,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Direct { .. } => "direct",
            Self::SystemdScope { .. } => "systemd",
        }
    }

    fn shim_command(&self, unit: &str) -> Command {
        match self {
            Self::Direct { shim } => crate::child::command(shim),
            Self::SystemdScope { shim } => {
                let mut command = crate::child::command("systemd-run");
                // The unit's name is new every time: a second shim for a turn must be able to
                // start, find the turn taken and leave, which is how a turn starts only once.
                command
                    .args([
                        "--user",
                        "--scope",
                        "--quiet",
                        "--collect",
                        // The tool's arguments are passed on as they are. Without this,
                        // systemd-run reads `${...}` in them as its own variables and empties
                        // them: a prompt or a script would arrive changed.
                        "--expand-environment=no",
                        "--unit",
                        unit,
                        "--",
                    ])
                    .arg(shim);
                command
            }
        }
    }

    /// The same launcher and lifetime scope used by an ordinary turn. No
    /// per-turn identity is carried in the environment of this persistent process.
    pub(crate) fn goal_lane_command(
        &self,
        socket: &Path,
        program: &str,
        options: &Path,
        cwd: &Path,
    ) -> Command {
        let unit = format!("clarp-codex-goal-{}", ids::hex(4));
        self.lane_command(&unit, "codex-goal-lane", socket, program, options, cwd)
    }

    /// The command that starts a lane process of the shim's `subcommand` (`codex-goal-lane`,
    /// `opencode-lane`), in a scope of its own named `unit` that outlives the turn that started
    /// it.
    pub(crate) fn lane_command(
        &self,
        unit: &str,
        subcommand: &str,
        socket: &Path,
        program: &str,
        options: &Path,
        cwd: &Path,
    ) -> Command {
        let mut command = self.shim_command(unit);
        command
            .arg(subcommand)
            .arg(socket)
            .arg(program)
            .arg(options)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        command
    }

    /// A Claude lane, under the same launcher and lifetime scope as an ordinary turn: the
    /// shim keeps one Claude Code for the agent between its turns. As for a Codex lane, no
    /// turn's identity is carried in its environment.
    pub(crate) fn claude_lane_command(&self, socket: &Path, options: &Path, cwd: &Path) -> Command {
        let mut command = self.shim_command(&format!("clarp-claude-lane-{}", ids::hex(4)));
        command
            .arg("claude-lane")
            .arg(socket)
            .arg(options)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        command
    }

    /// The command that starts a shim for this order.
    pub fn command(&self, order: &ShimOrder) -> Command {
        let mut command =
            self.shim_command(&format!("clarp-turn-{}-{}", order.turn.0, ids::hex(4)));
        if order.prompt_as_file {
            command.arg("--prompt-as-file");
        }
        if order.streams_input {
            command.args(["--stdin-until", "result"]);
        }
        if let Some(session) = &order.named_session {
            command.arg("--named-session").arg(session);
        }
        if let Some((signal, wait_ms)) = order.before_stop {
            command.args(["--before-stop", signal, &wait_ms.to_string()]);
        }
        let program = if order.program == "clarp-shim" {
            match self {
                Self::Direct { shim } | Self::SystemdScope { shim } => shim.as_path(),
            }
        } else {
            Path::new(&order.program)
        };
        command
            .arg("--spool")
            .arg(&order.spool)
            .arg("--socket")
            .arg(&order.socket)
            .arg("--cwd")
            .arg(&order.cwd)
            .arg("--stdin-file")
            .arg(&order.stdin_file)
            .arg("--")
            .arg(program)
            .args(&order.args);

        for (name, value) in &order.env {
            command.env(name, value);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        command
    }

    /// Starts a shim and waits until it says the turn is its own and the tool is up, or ends.
    /// A Stop of the turn that came before the shim was started starts nothing; one that came
    /// while it started is given to it as soon as it is ready, before anyone follows it.
    pub fn launch(&self, order: &ShimOrder, starting: &Starting) -> Launched {
        if let Some(dir) = order.socket.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if !starting.may_start() {
            return Launched::Stopped;
        }
        let mut child = match self.command(order).spawn() {
            Ok(child) => child,
            Err(error) => {
                return Launched::NoShim(format!("the shim could not be started: {error}"));
            }
        };
        let mut said = String::new();
        if let Some(out) = child.stdout.take() {
            let _ = BufReader::new(out).read_line(&mut said);
        }
        if said.trim() == "ready" {
            if let Some(grace_ms) = starting.started() {
                ask_to_stop(&order.socket, grace_ms);
            }
            return Launched::Ready(child);
        }
        let launched = match child.wait() {
            Ok(status) => match status.code() {
                Some(code) if code == i32::from(EXIT_TURN_TAKEN) => Launched::TurnTaken,
                Some(code) if code == i32::from(EXIT_NOT_STARTED) => Launched::SaidWhy,
                code => Launched::Failed(format!(
                    "the shim ended before it had the turn (exit {code:?})"
                )),
            },
            Err(error) => Launched::Failed(format!("the shim was lost: {error}")),
        };
        if matches!(launched, Launched::TurnTaken) {
            // The shim that has the turn makes its spool before it listens (issue 726). Until
            // it listens this launch is still starting, so a Stop that comes meanwhile is kept;
            // once it listens, that Stop is told to it, as to a shim of this launch's own, and
            // it is followed from there.
            let asked = if listens_within(&order.socket, TAKEN_LISTENS_WITHIN) {
                starting.started()
            } else {
                starting.over()
            };
            if let Some(grace_ms) = asked {
                ask_to_stop(&order.socket, grace_ms);
            }
            return launched;
        }
        // A Stop asked of a launch that came to nothing goes with it: no later launch is
        // stopped by it.
        let _ = starting.over();
        launched
    }

    /// Starts a shim for a turn and follows it to its end. Blocks for as long as the turn runs.
    pub fn launch_and_follow(&self, order: &ShimOrder, starting: &Starting, tell: &dyn Fn(Told)) {
        match self.launch(order, starting) {
            Launched::Ready(mut child) => {
                follow(&order.socket, tell);
                let _ = child.wait();
            }
            Launched::TurnTaken => follow(&order.socket, tell),
            Launched::SaidWhy => tell(Told::SpoolChanged),
            Launched::Failed(reason) | Launched::NoShim(reason) => tell(Told::Failed(reason)),
            // Nothing was started: the turn is gone at once, as one held for an account is.
            Launched::Stopped => tell(Told::Gone),
        }
    }
}

pub(crate) async fn gate_steering(order: &mut ShimOrder, versions: &crate::cli_version::Cache) {
    if !order.args.iter().any(|arg| arg == REPLAY_USER_MESSAGES) {
        return;
    }
    // This is the launch thread. Dispatch consults what the shim recorded; it does not probe.
    let version = versions.answer(PathBuf::from(&order.program)).await;
    if !version.is_some_and(|version| clarp_kernel::steering::supported_version(&version)) {
        order.args.retain(|arg| arg != REPLAY_USER_MESSAGES);
        // A Claude Code that would not say what it read is given its one message and no more.
        order.streams_input = false;
    }
}

/// How long a launch that found its turn taken waits for the shim that took it to listen.
const TAKEN_LISTENS_WITHIN: Duration = Duration::from_secs(10);

/// Follows the shim at this socket until it is gone: says when its spool may have grown, and
/// at the end that nothing answers any more. Blocks for as long as the shim lives.
pub fn follow(socket: &Path, tell: &dyn Fn(Told)) {
    if let Ok(mut shim) = UnixStream::connect(socket) {
        let asked = serde_json::to_string(&Request::Follow)
            .map(|line| shim.write_all(format!("{line}\n").as_bytes()).is_ok())
            .unwrap_or(false);
        if asked {
            // Everything the shim sends on this connection is a hint, its reply included.
            let mut hints = [0u8; 4096];
            'follow: loop {
                let _ = shim.set_read_timeout(None);
                match shim.read(&mut hints) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
                tell(Told::SpoolChanged);
                // Coalesce further hints arriving within STRIDE while reacting to EOF
                // immediately instead of sleeping through the stride after shim exit.
                let deadline = std::time::Instant::now() + STRIDE;
                let mut saw_more = false;
                while let Some(remaining) =
                    deadline.checked_duration_since(std::time::Instant::now())
                {
                    if remaining.is_zero() {
                        break;
                    }
                    let _ = shim.set_read_timeout(Some(remaining));
                    match shim.read(&mut hints) {
                        Ok(0) => break 'follow,
                        Ok(_) => saw_more = true,
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                            ) =>
                        {
                            break;
                        }
                        Err(_) => break 'follow,
                    }
                }
                if saw_more {
                    tell(Told::SpoolChanged);
                }
            }
        }
    }
    // Whatever the shim wrote last, and then the news that it is gone.
    tell(Told::SpoolChanged);
    tell(Told::Gone);
}

/// A bounded takeover exchange on a fresh connection. An absent reply is uncertain
/// because the shim may already have recorded the decision.
pub(crate) fn takeover_request(socket: &Path, request: Request) -> Option<Reply> {
    let mut shim = UnixStream::connect(socket).ok()?;
    shim.set_read_timeout(Some(STOP_TIMEOUT)).ok()?;
    shim.set_write_timeout(Some(STOP_TIMEOUT)).ok()?;
    let mut line = serde_json::to_vec(&request).ok()?;
    line.push(b'\n');
    shim.write_all(&line).ok()?;
    let mut answer = String::new();
    BufReader::new(shim)
        .take(4096)
        .read_line(&mut answer)
        .ok()?;
    serde_json::from_str(&answer).ok()
}

/// Asks the shim at this socket to end its tool. A shim that is not there has nothing to end.
/// A turn whose shim may still be starting is stopped through its launch instead
/// ([`Launches::stop`]).
pub fn stop(socket: &Path, grace_ms: u64) {
    ask_to_stop(socket, grace_ms);
}

/// Sends a Stop to the shim at this socket, if one is there.
fn ask_to_stop(socket: &Path, grace_ms: u64) {
    let Ok(mut shim) = UnixStream::connect(socket) else {
        return;
    };
    let _ = shim.set_read_timeout(Some(STOP_TIMEOUT));
    let _ = shim.set_write_timeout(Some(STOP_TIMEOUT));
    let Ok(line) = serde_json::to_string(&Request::Stop { grace_ms }) else {
        return;
    };
    if shim.write_all(format!("{line}\n").as_bytes()).is_ok() {
        let mut reply = String::new();
        let _ = BufReader::new(shim).read_line(&mut reply);
    }
}

/// How lately a turn's spool was written for the shim that wrote it to be taken as one that may
/// still be starting (issue 728): a shim makes its spool before it listens.
pub const STARTING_SPOOL: Duration = Duration::from_secs(30);

/// Whether a shim of this turn may still be starting: one of these spools was written within
/// [`STARTING_SPOOL`]. Only the files' times are read: a spool is never opened, and its lock
/// is never taken or tested, since a shim that starts could lose its turn to that.
pub fn may_be_starting(spools: &[PathBuf]) -> bool {
    let now = std::time::SystemTime::now();
    spools.iter().any(|spool| {
        std::fs::metadata(spool)
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| now.duration_since(at).unwrap_or_default() < STARTING_SPOOL)
    })
}

/// The spools of every attempt of a turn in this agent's spool directory (`7.jsonl`,
/// `7.2.jsonl`, the fork's `7.1001.jsonl`), as the directory lists them.
pub fn spools_of(dir: &Path, turn: TurnId) -> Vec<PathBuf> {
    let (whole, attempts) = (format!("{}.jsonl", turn.0), format!("{}.", turn.0));
    let Ok(listed) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    listed
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name == whole
                        || name.strip_prefix(&attempts).is_some_and(|rest| {
                            rest.strip_suffix(".jsonl").is_some_and(|n| {
                                !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                            })
                        })
                })
        })
        .collect()
}

/// Follows the shim of a turn that this Host did not launch: one that ran on while the Host was
/// away (issue 728). A shim that may still be starting is given until it listens, as a launch
/// that found its turn taken gives it (issue 726); one long gone is found gone at once.
pub fn follow_rejoined(socket: &Path, starting: bool, tell: &dyn Fn(Told)) {
    if starting {
        let _ = listens_within(socket, TAKEN_LISTENS_WITHIN);
    }
    follow(socket, tell);
}

/// Stops the shim of a turn that this Host did not launch: a shim that may still be starting is
/// told once it listens, so that the Stop is not lost in the moment before it does.
pub fn stop_rejoined(socket: &Path, grace_ms: u64, starting: bool) {
    if starting {
        let _ = listens_within(socket, TAKEN_LISTENS_WITHIN);
    }
    ask_to_stop(socket, grace_ms);
}

/// Whether a shim answers at this socket, asked again for up to `within` while none does.
fn listens_within(socket: &Path, within: Duration) -> bool {
    let until = std::time::Instant::now() + within;
    loop {
        if takeover_request(socket, Request::Ping).is_some() {
            return true;
        }
        if std::time::Instant::now() >= until {
            return false;
        }
        std::thread::sleep(STRIDE);
    }
}

/// Where one launch of a turn's shim stands, as far as a Stop of that turn is concerned. The
/// agent hands it to the launch and keeps it in its [`Launches`] (issue 722: a Stop that came
/// before the shim listened on its socket found nothing there and was lost, and the turn it
/// had said it ended ran on).
#[derive(Debug, Clone, Default)]
pub struct Starting(Arc<Mutex<Start>>);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Start {
    /// The shim is not started yet, or not ready.
    #[default]
    Starting,
    /// A Stop came meanwhile, with this grace.
    StopAsked(u64),
    /// The shim said it is ready: a Stop goes to its socket.
    Started,
    /// The launch came to nothing.
    Over,
}

impl Starting {
    fn state(&self) -> MutexGuard<'_, Start> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A Stop of this launch's turn. Answers `true` when the launch carries it out: it starts
    /// nothing, or tells the shim as soon as it is ready, once however many Stops come.
    /// `false`: the launch is over, and the Stop is for the shim's socket, if any.
    pub fn stop(&self, grace_ms: u64) -> bool {
        let mut state = self.state();
        match *state {
            Start::Starting => {
                *state = Start::StopAsked(grace_ms);
                true
            }
            Start::StopAsked(_) => true,
            Start::Started | Start::Over => false,
        }
    }

    /// Whether the shim may still be started. One stopped first never is.
    fn may_start(&self) -> bool {
        let mut state = self.state();
        if matches!(*state, Start::StopAsked(_)) {
            *state = Start::Over;
        }
        *state == Start::Starting
    }

    /// The shim is ready. Answers the grace of a Stop that came while it started.
    fn started(&self) -> Option<u64> {
        let mut state = self.state();
        let asked = match *state {
            Start::StopAsked(grace_ms) => Some(grace_ms),
            _ => None,
        };
        *state = Start::Started;
        asked
    }

    /// The launch came to nothing. Answers the grace of a Stop that came meanwhile, which
    /// goes with it.
    fn over(&self) -> Option<u64> {
        let mut state = self.state();
        let asked = match *state {
            Start::StopAsked(grace_ms) => Some(grace_ms),
            _ => None,
        };
        *state = Start::Over;
        asked
    }

    /// Whether a launch still holds this and has not come to the end of starting.
    fn under_way(&self) -> bool {
        Arc::strong_count(&self.0) > 1
            && matches!(*self.state(), Start::Starting | Start::StopAsked(_))
    }
}

/// An agent's launches whose shims are starting, each by its turn and socket.
#[derive(Debug, Default)]
pub struct Launches(Vec<(TurnId, PathBuf, Starting)>);

impl Launches {
    /// A launch of this turn's shim at this socket begins: what it is to be handed.
    pub fn begin(&mut self, turn: TurnId, socket: &Path) -> Starting {
        self.0.retain(|(_, _, starting)| starting.under_way());
        let starting = Starting::default();
        self.0.push((turn, socket.to_path_buf(), starting.clone()));
        starting
    }

    /// A Stop of this turn, whose shim listens at this socket. Answers `true` when a launch of
    /// that very turn is starting the shim and carries the Stop out; `false` when the Stop is
    /// for the socket.
    pub fn stop(&mut self, turn: TurnId, socket: &Path, grace_ms: u64) -> bool {
        self.0.retain(|(_, _, starting)| starting.under_way());
        self.0
            .iter()
            .find(|(own, at, _)| *own == turn && at == socket)
            .is_some_and(|(_, _, starting)| starting.stop(grace_ms))
    }
}

/// Try once. After an ambiguous socket outcome the actor still waits for stdout evidence.
pub async fn steer(socket: &Path, input: clarp_actor::Steering) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    let request = match input {
        clarp_actor::Steering::Stdin(data) => Request::Stdin { data },
        clarp_actor::Steering::Words { id, text } => Request::Steer { id, text },
    };
    let Ok(line) = serde_json::to_string(&request) else {
        return;
    };
    let attempt = async {
        let mut shim = tokio::net::UnixStream::connect(socket).await?;
        shim.write_all(format!("{line}\n").as_bytes()).await?;
        let mut reply = String::new();
        tokio::io::BufReader::new(shim).read_line(&mut reply).await
    };
    let _ = tokio::time::timeout(STOP_TIMEOUT, attempt).await;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "launcher_tests.rs"]
mod tests;
