//! The lane layer: an agent's tool kept alive between its chat turns, in one process under the
//! shim, while the owner's switch for that tool is on (issues 742 and 761). What every lane
//! shares lives here, whatever tool it keeps:
//!
//! - the owner's settings in `config.toml`: one switch per tool, the idle time, the count of
//!   lanes and the memory budget shared by all ([`Settings`]);
//! - where a lane listens, and how it is asked, watched, retired and known to have left
//!   ([`Endpoint`]);
//! - the registry: room is made across every tool's lanes, by default from the memory the
//!   machine has free ([`Memory`], issue 792), else within a fixed count and memory budget, the
//!   longest idle leaving first;
//! - whether a running lane is used as it is or retired and started again: another thread,
//!   other options (model, prompt, provider, ...), or what its driver says it kept;
//! - the turn-identity file its tools read the running turn from ([`TURN_FILE_ENV`]);
//! - an attempt that reached nothing of the tool offered once more to a new lane, after a
//!   changed login ([`clarp_shim::lane::LOGIN_CHANGED`]) or a lane that left by itself.
//!
//! A tool's driver adds what is its own: how its process is started, what its digest covers,
//! and its requests. [`codex`] is the Codex app-server's; [`claude`] is Claude Code's
//! stream-json on stdin, which starts from a turn's own order (no turn waits for a cold lane).
//! The lane process's side of the same lifecycle is the shim's `lane_*` modules. What holds
//! with a lane and without one is `server-rs/docs/lanes.md`.

pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod gateway;
mod gateway_mcp;
#[cfg(test)]
mod gateway_tests;
mod gate;
mod holder;
pub(crate) mod muse;
pub(crate) mod opencode;
mod endpoint;
mod room;
mod scope;

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_STATE: u64 = 8 * 1024 * 1024;
// A first mutation may wait for thread/resume and its own result.
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// What a lane's tools find the identity of its running turn in, in the lane's environment
/// only. A tool reads it where `CLARP_PROVIDER_TURN` is not set.
pub(crate) const TURN_FILE_ENV: &str = "CLARP_PROVIDER_TURN_FILE";

/// The tools whose chat turns can run on a lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tool {
    Codex,
    Claude,
    Muse,
    /// OpenCode's `serve`, for agents of `opencode` and of `deepseek` (issue 763).
    OpenCode,
}

impl Tool {
    pub(crate) const ALL: [Self; 4] = [Self::Codex, Self::Claude, Self::Muse, Self::OpenCode];

    /// The tool of an agent's backend, where that tool has a lane.
    pub(crate) fn of(backend: &str) -> Option<Self> {
        match backend {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            "muse" => Some(Self::Muse),
            "opencode" | "deepseek" => Some(Self::OpenCode),
            _ => None,
        }
    }

    /// The owner's switch that runs this tool's chat turns on lanes.
    pub(crate) fn switch(self) -> &'static str {
        match self {
            Self::Codex => "codex_chat_lane",
            Self::Claude => "claude_chat_lane",
            Self::Muse => "muse_chat_lane",
            Self::OpenCode => "opencode_chat_lane",
        }
    }

    /// What ends the name of this tool's lane sockets in the run folder, after the agent's id.
    fn suffix(self) -> &'static str {
        match self {
            Self::Codex => "-cxg.sock",
            Self::Claude => "-cll.sock",
            Self::Muse => "-mus.sock",
            Self::OpenCode => clarp_shim::opencode_lane::SOCKET_SUFFIX,
        }
    }

    /// How the tool is named in what the Host answers its apps (`GET /lane-settings`).
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Muse => "muse",
            Self::OpenCode => "opencode",
        }
    }

    /// How the tool is named in the words of a refusal.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Muse => "Muse",
            Self::OpenCode => "OpenCode",
        }
    }

    /// What a lane of this tool counts at in the memory budget before it has weighed itself,
    /// the one about to start among them, in bytes.
    fn typical_bytes(self) -> u64 {
        match self {
            // An idle app-server with its shim, measured by `tools/turn-timings` (issue 761).
            Self::Codex => 270 * MIB,
            // A kept Claude Code on Sonnet with no MCP server weighed 159 MiB after a turn
            // (24 Nov 2026); an agent's MCP servers and the shim add to it.
            Self::Claude => 300 * MIB,
            // An idle `muse serve` with its session, measured on Muse 1.4.25 (issue 762):
            // 255 MiB of PSS idle, 294-300 MiB after a few turns.
            Self::Muse => 300 * MIB,
            // An `opencode serve` after a turn or two: 571-590 MiB of PSS (issue 763).
            Self::OpenCode => 590 * MIB,
        }
    }
}

pub(crate) const MIB: u64 = 1024 * 1024;

/// The idle time is shared by every tool's lanes. It keeps the name it had when Codex had the
/// only lane, so an installed config (and `install-host`, which carries it) behaves as before.
pub(crate) const IDLE_MINUTES: &str = "codex_lane_idle_minutes";
/// Default idle eviction timeout for Codex app-server lanes when `codex_lane_idle_minutes` is
/// not explicitly set in `config.toml`: Codex app-servers hold ~250-350 MiB each, so evicting
/// idle ones after 3 minutes avoids piling up multi-GB swap pressure.
pub(crate) const CODEX_IDLE_DEFAULT_MINUTES: u64 = 3;
/// Maximum number of idle Codex lanes kept warm at once in `auto` mode.
pub(crate) const CODEX_IDLE_MAX: usize = 4;
/// The cap: the memory all lanes of this Host may hold together, in MiB (the lead's decision of
/// 24 Nov 2026, issue 761).
pub(crate) const MEMORY_MB: &str = "lane_memory_mb";
/// 2,200 MB unless the owner says: what he approved for the Codex lane (eight lanes at about
/// 270 MB each), so switching on lanes of other tools never quietly raises what he agreed to.
const MEMORY_MB_DEFAULT: u64 = 2_200;
/// The count of lanes this Host keeps, of every tool, the one about to start included: a limit
/// beside the budget, with the meaning it had when it was the only one (the lead's decision of
/// 25 Nov 2026). Idle Codex lanes measure 83-142 MiB of PSS, so the budget alone would keep
/// 15-20 of them; the count keeps the eight the owner agreed to.
pub(crate) const MOST: &str = "codex_lane_most";
/// How the limits are set: `"auto"` (the default) from the memory the machine has free, bounded
/// by `ceiling` and any explicitly configured `codex_lane_most` / `lane_memory_mb`, or `"fixed"`
/// by [`MOST`] and [`MEMORY_MB`] as before.
pub(crate) const LIMITS: &str = "lane_limits";
/// In auto: the share of the machine's memory, in percent, kept free of new lanes.
pub(crate) const RESERVE_PERCENT: &str = "lane_reserve_percent";
const RESERVE_PERCENT_DEFAULT: u64 = 20;
/// Hard maximum count of live lanes in auto mode (bounded further by `codex_lane_most` when
/// explicitly configured in `config.toml`).
pub(crate) const CEILING: &str = "lane_ceiling";
const CEILING_DEFAULT: usize = 24;

/// How the limits of lanes are set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// From the memory the machine has free when a lane starts: a lane starts while what is
    /// free after it stays above the reserve, however many lanes run.
    Auto,
    /// By the count and the memory budget the owner set.
    Fixed,
}

impl Mode {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Fixed => "fixed",
        }
    }

    pub(crate) fn named(name: &str) -> Option<Self> {
        [Self::Auto, Self::Fixed]
            .into_iter()
            .find(|mode| mode.name() == name)
    }

    /// The mode where the owner's config sets none: auto, unless the Host was started with
    /// `--lane-limits-default` (a test's Host runs fixed).
    fn default() -> Self {
        DEFAULT_MODE.get().copied().unwrap_or(Self::Auto)
    }
}

/// Set once at the Host's start from `--lane-limits-default`.
static DEFAULT_MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();

/// The lanes' mode where the owner's config sets none, from the Host's start.
pub(crate) fn set_default_mode(mode: Mode) {
    if DEFAULT_MODE.set(mode).is_err() {
        eprintln!(
            "clarp-host: the lanes' default mode was set already; {} is not taken",
            mode.name()
        );
    }
}

/// What the machine's memory is now, from `/proc/meminfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Memory {
    /// `MemAvailable`: what new processes can have without the machine swapping.
    pub available: u64,
    /// `MemTotal`.
    pub total: u64,
}

impl Memory {
    /// Read now: a file read, no process started. `None` where it cannot be read.
    pub(crate) fn read() -> Option<Self> {
        Self::of(&std::fs::read_to_string("/proc/meminfo").ok()?)
    }

    /// Of the text of `/proc/meminfo`, which counts in kB.
    pub(crate) fn of(text: &str) -> Option<Self> {
        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(':'))
                .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
                .map(|kb| kb.saturating_mul(1024))
        };
        Some(Self {
            available: field("MemAvailable")?,
            total: field("MemTotal")?,
        })
    }
}

/// What must stay free of lanes, in auto.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Free {
    /// What the machine had free when the room was read.
    pub available: u64,
    /// What must stay free after a lane starts.
    pub reserve: u64,
}

/// The limits all lanes of a Host are kept within, whatever their tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Room {
    /// Live lanes, the one about to start included.
    pub most: usize,
    /// Bytes they may hold together.
    pub budget: u64,
    /// In auto: what the machine must keep free. A lane that leaves gives back what it weighed.
    pub free: Option<Free>,
    /// Maximum number of idle Codex lanes kept warm at once (in auto mode).
    pub max_idle_codex: Option<usize>,
}

impl Room {
    /// Whether `live` lanes holding `held` bytes fit, a new one of `new` bytes among them, once
    /// lanes that weighed `freed` bytes together have left.
    fn fits(&self, live: usize, held: u64, new: u64, freed: u64) -> bool {
        live <= self.most
            && held <= self.budget
            && self.free.is_none_or(|free| {
                free.available.saturating_add(freed) >= free.reserve.saturating_add(new)
            })
    }
}

/// The owner's settings of lanes, in this Host's `config.toml`, read anew at each use so they
/// change without a build or a restart. Top-level keys, before any table:
///
/// ```toml
/// codex_chat_lane = true        # Codex chat turns run on the agent's lane (default false)
/// claude_chat_lane = true       # Claude chat turns run on a kept Claude Code (default false)
/// muse_chat_lane = true         # Muse chat turns run on the agent's lane (default false)
/// opencode_chat_lane = true     # OpenCode and DeepSeek chat turns run on the agent's kept
///                               # `opencode serve` (default false)
/// codex_lane_idle_minutes = 15  # a lane with no turn and no goal leaves after this long
/// lane_limits = "auto"          # from the memory free (default), or "fixed" by the two below
/// lane_reserve_percent = 20     # auto: of the machine's memory, kept free of new lanes
/// lane_ceiling = 24             # read and told, and bounds nothing: auto has no count
/// codex_lane_most = 8           # fixed: live lanes this Host keeps, of every tool
/// lane_memory_mb = 2200         # fixed: and what they may hold together (PSS); a lane starts
///                               # only when both allow it, the longest idle one leaving first
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Settings {
    /// Each tool's switch, in the order of [`Tool::ALL`].
    chat: [bool; Tool::ALL.len()],
    pub idle_ms: u64,
    /// Whether `codex_lane_idle_minutes` was explicitly configured in `config.toml`.
    pub idle_configured: bool,
    /// Live lanes this Host keeps, the one about to start included.
    pub most: usize,
    /// Whether `codex_lane_most` was explicitly configured in `config.toml`.
    pub most_configured: bool,
    /// Bytes all lanes of this Host may hold together.
    pub budget: u64,
    /// Whether `lane_memory_mb` was explicitly configured in `config.toml`.
    pub budget_configured: bool,
    pub mode: Mode,
    /// In auto: percent of the machine's memory kept free of new lanes.
    pub reserve_percent: u64,
    /// Hard upper bound on live lanes in auto mode ([`CEILING`]).
    pub ceiling: usize,
}

impl Settings {
    pub(crate) fn read() -> Self {
        Self::of(crate::owner::OwnerFile::new(config_path()).read().as_ref())
    }

    pub(crate) fn of(file: Option<&toml::Table>) -> Self {
        let positive = |key: &str| {
            file.and_then(|file| file.get(key))
                .and_then(toml::Value::as_integer)
                .filter(|n| *n > 0)
        };
        let number = |key: &str, default: i64| positive(key).unwrap_or(default);
        let idle_opt = positive(IDLE_MINUTES);
        let most_opt = positive(MOST);
        let budget_opt = positive(MEMORY_MB);
        Self {
            chat: Tool::ALL.map(|tool| {
                file.and_then(|file| file.get(tool.switch()))
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false)
            }),
            idle_ms: u64::try_from(idle_opt.unwrap_or(15))
                .unwrap_or(15)
                .saturating_mul(60_000),
            idle_configured: idle_opt.is_some(),
            most: usize::try_from(most_opt.unwrap_or(8)).unwrap_or(8),
            most_configured: most_opt.is_some(),
            budget: budget_opt
                .and_then(|mb| u64::try_from(mb).ok())
                .filter(|mb| *mb > 0)
                .unwrap_or(MEMORY_MB_DEFAULT)
                .saturating_mul(MIB),
            budget_configured: budget_opt.is_some(),
            mode: file
                .and_then(|file| file.get(LIMITS))
                .and_then(toml::Value::as_str)
                .and_then(Mode::named)
                .unwrap_or_else(Mode::default),
            reserve_percent: u64::try_from(number(
                RESERVE_PERCENT,
                i64::try_from(RESERVE_PERCENT_DEFAULT).unwrap_or(20),
            ))
            .unwrap_or(RESERVE_PERCENT_DEFAULT)
            .clamp(5, 50),
            ceiling: usize::try_from(number(
                CEILING,
                i64::try_from(CEILING_DEFAULT).unwrap_or(24),
            ))
            .unwrap_or(CEILING_DEFAULT),
        }
    }

    /// Idle eviction timeout for `tool`: uses the explicitly configured `codex_lane_idle_minutes`
    /// when present, otherwise 3 minutes for Codex (heavy app-server) and 15 minutes for others.
    pub(crate) fn idle_ms_for(&self, tool: Tool) -> u64 {
        if self.idle_configured {
            self.idle_ms
        } else if tool == Tool::Codex {
            CODEX_IDLE_DEFAULT_MINUTES.saturating_mul(60_000)
        } else {
            self.idle_ms
        }
    }

    /// The limits a new lane is started within, the machine's memory read now.
    pub(crate) fn room(&self) -> Room {
        self.room_with(Memory::read())
    }

    /// The limits with the machine's memory as `memory` says. In auto, `ceiling` always bounds
    /// live lane count, explicitly configured `codex_lane_most` and `lane_memory_mb` are enforced
    /// as hard caps alongside the free-memory reserve, and idle Codex lanes are capped. A machine
    /// whose memory cannot be read keeps the fixed limits.
    pub(crate) fn room_with(&self, memory: Option<Memory>) -> Room {
        match (self.mode, memory) {
            (Mode::Auto, Some(memory)) => {
                let most = if self.most_configured {
                    self.ceiling.min(self.most)
                } else {
                    self.ceiling
                };
                let budget = if self.budget_configured {
                    self.budget
                } else {
                    u64::MAX
                };
                Room {
                    most,
                    budget,
                    free: Some(Free {
                        available: memory.available,
                        reserve: self.reserve_of(memory),
                    }),
                    max_idle_codex: Some(CODEX_IDLE_MAX.min(most)),
                }
            }
            _ => Room {
                most: self.most,
                budget: self.budget,
                free: None,
                max_idle_codex: None,
            },
        }
    }

    /// What auto keeps free of new lanes on a machine with `memory`.
    pub(crate) fn reserve_of(&self, memory: Memory) -> u64 {
        memory.total / 100 * self.reserve_percent
    }

    /// Whether the owner runs this tool's chat turns on lanes.
    pub(crate) fn chat(&self, tool: Tool) -> bool {
        Tool::ALL
            .iter()
            .position(|each| *each == tool)
            .is_some_and(|at| self.chat[at])
    }
}

/// The Host's own `config.toml`, where the owner's settings of lanes are: what [`Settings::read`]
/// reads and `POST /lane-settings` writes. `None` on a Host named no folder (`--config`): its
/// lanes take their defaults, and nothing is written (issue 780).
pub(crate) fn config_path() -> Option<PathBuf> {
    crate::config::host_config_file()
}

/// Before the agent's tool is opened by hand on its conversation (`GET /terminal/<session>`),
/// an idle lane of the agent's, of any tool, is retired and waited for until its tool has
/// exited: one writer per conversation. Blocking, for at most [`LEAVE_WAIT`]: an idle lane
/// that has not let go by then (its tool hangs on its way out) is ended with its tool and said
/// once in the Host's log, rather than holding the request and the agent's lease (reviews of
/// 25 Nov 2026). False: a lane refused to leave because it runs work of its own, or was too
/// slow to say what it does, and the terminal is refused as it is while any turn of the agent
/// runs (issue #770).
pub(crate) fn make_way_if_idle(run: &Path, agent_id: &str) -> bool {
    make_way_within(run, agent_id, LEAVE_WAIT)
}

/// How long a turn or the terminal waits for a lane asked to leave to let go, before the lane
/// is ended by its process id and the turn or terminal goes on without it (issue #772): no
/// turn waits on a lane's exit without a bound.
pub(crate) const LEAVE_WAIT: Duration = Duration::from_secs(15);
/// How long a turn waits for a lane on its way out (refused for its login, retired or idle, its
/// socket gone and its owner lock still held) to let go before it starts the lane in its place:
/// a lane's tool is given 2 s to end before its group is ended (the shim's `EXIT_LIMIT`), and a
/// cold start costs about as much as this. A turn never waits the 15 s of [`LEAVE_WAIT`] for one:
/// one that has not let go by then is left as it is, the turn runs in a process of its own at
/// once, and the lane starts for the next turn (issue 860). Retirements, and any wait no turn
/// stands behind, keep [`LEAVE_WAIT`].
pub(crate) const TURN_LEAVE_WAIT: Duration = Duration::from_secs(3);
/// How often a lane asked to leave for another's room is looked at for its socket going, while
/// its answer is waited for.
const LEAVING_LOOK: Duration = Duration::from_millis(20);
/// How long an optional lane start waits for an idle lane to acknowledge retirement or drop its
/// socket before giving up on that idle lane and falling back cold (issue #908: bounded well
/// below `RPC_TIMEOUT` so a hung idle lane never delays first output by 30 s, while still
/// allowing mixed-rollout lanes that answer after reaping their tool within ~1–2 s).
const ROOM_RETIRE_WAIT: Duration = Duration::from_secs(2);
/// How long a room scan waits for a lane to answer `Inspect` before skipping it.
const ROOM_INSPECT_WAIT: Duration = Duration::from_secs(2);
/// How long a lane ended by its process id is given to have let go of its owner lock.
const ENDED_WAIT: Duration = Duration::from_secs(2);
/// How often a bounded wait looks at the owner lock again.
const RELEASE_LOOK: Duration = Duration::from_millis(100);

fn make_way_within(run: &Path, agent_id: &str, bound: Duration) -> bool {
    // Every tool's lane is asked, also after one refused. Each is retired as a turn's would be
    // (issue 861): from when it is seen leaving, TURN_LEAVE_WAIT before what is left of an idle
    // lane is ended; before that, at most `bound`.
    let mut made_way = true;
    for tool in Tool::ALL {
        made_way &= Endpoint::of(tool, run, agent_id)
            .retire_for_a_turn_within(bound, TURN_LEAVE_WAIT.min(bound))
            .is_ok();
    }
    made_way
}

/// How long a turn the owner sent keeps an agent's lane his (the owner's rule of 25 Nov 2026).
const OWNERS_TURN: Duration = Duration::from_secs(30 * 60);
/// How long a chat the owner has open keeps its agent's lane his after its last mark: a
/// connection that watches the chat marks it every `VIEW_MARK_EVERY` while it is open.
const OWNERS_VIEW: Duration = Duration::from_secs(60);
pub(crate) const VIEW_MARK_EVERY: Duration = Duration::from_secs(15);

/// A turn of origin user started for this agent: its lanes are the owner's for half an hour.
/// Kept as a file's time in the run folder, where lanes already keep what each other may read,
/// so a lane's room is decided without asking the agent's thread. Blocking, and short.
pub(crate) fn mark_owners_turn(run: &Path, agent_id: &str) {
    touch(&run.join(format!("{agent_id}-owner-turn.mark")));
}

/// A chat of this agent is open on one of the owner's devices (a connection watches it live).
pub(crate) fn mark_owners_view(run: &Path, agent_id: &str) {
    touch(&run.join(format!("{agent_id}-owner-view.mark")));
}

fn touch(path: &Path) {
    let _ = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()));
}

/// Whether this agent's lanes are the owner's: a turn of his within half an hour, or a chat of
/// it open on one of his devices. Every other lane is the agents' own (helpers, janitors,
/// one agent asking another).
fn owners(run: &Path, agent_id: &str) -> bool {
    let fresh = |name: &str, within: Duration| {
        std::fs::metadata(run.join(format!("{agent_id}-{name}.mark")))
            .and_then(|meta| meta.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age <= within))
    };
    fresh("owner-turn", OWNERS_TURN) || fresh("owner-view", OWNERS_VIEW)
}

/// A turn of its own process holds its conversation's lock (under `locks`, named by `thread`)
/// shared for its whole life: `flock --shared --nonblock --no-fork LOCK` before its program. A
/// lane holds the same lock exclusive for as long as its tool lives, so the conversation never
/// has two writers; a turn that finds it held fails at once. `shim` is the launcher's own shim,
/// named here for a program given as `clarp-shim`, which the launcher would otherwise name.
pub(crate) fn guard_exec(
    order: &mut clarp_actor::ShimOrder,
    locks: &Path,
    thread: &str,
    shim: &Path,
) -> io::Result<()> {
    guard_exec_with(order, locks, thread, shim, &["--shared", "--nonblock"])
}

/// Like [`guard_exec`], taking a per-agent conversation lock exclusively (`--exclusive`) with a
/// bounded wait (`--timeout <wait_secs>`), so two per-turn processes of the same agent cannot
/// write or fork the same session concurrently while still allowing a killed turn's short-lived
/// descendant to release its inherited lock descriptor (issue #1003).
pub(crate) fn guard_exec_exclusive_wait(
    order: &mut clarp_actor::ShimOrder,
    locks: &Path,
    thread: &str,
    shim: &Path,
    wait_secs: u64,
) -> io::Result<()> {
    let wait = wait_secs.to_string();
    guard_exec_with(
        order,
        locks,
        thread,
        shim,
        &["--exclusive", "--timeout", &wait],
    )
}

fn guard_exec_with(
    order: &mut clarp_actor::ShimOrder,
    locks: &Path,
    thread: &str,
    shim: &Path,
    flags: &[&str],
) -> io::Result<()> {
    std::fs::create_dir_all(locks)?;
    let lock = clarp_shim::lane::thread_lock(locks, thread);
    if order.program == "clarp-shim" {
        order.program = shim.to_string_lossy().into_owned();
    }
    let program = std::mem::replace(&mut order.program, "flock".into());
    let args = std::mem::take(&mut order.args);
    order.args = flags.iter().map(|flag| (*flag).to_owned()).collect();
    order.args.push("--no-fork".into());
    order.args.push(lock.to_string_lossy().into_owned());
    order.args.push(program);
    order.args.extend(args);
    Ok(())
}

/// Where an agent's lane keeps the identity of its running turn.
pub(crate) fn turn_file(run: &Path, agent_id: &str) -> PathBuf {
    run.join(format!("{agent_id}-turn.token"))
}

/// Whether a lane that runs is used as it is or must make way for a new one.
#[derive(Debug)]
pub(crate) enum Place {
    /// The lane that runs is the one wanted, or still runs work for the same thread: use it.
    Kept,
    /// No lane runs now, room has been made, and a new one may start. Its place is counted for
    /// every other start from here: the start keeps the admission while it launches the lane,
    /// says [`gate::Admission::visible`] once the lane is ready, and drops it where the launch
    /// fails or is given up, which gives the place back.
    Free(gate::Admission),
    /// No place is free within both limits, and the lane is not one a turn needs: it does not
    /// start, and the turn runs in a process of its own (issue 786).
    Full,
}

/// What a lane's start may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Want {
    /// A native goal's lane: it starts even past the limits, and counts.
    Needed,
    /// A chat turn's lane: it starts within the limits, else its turn runs in a process of its
    /// own (`Place::Full`).
    Optional,
}

/// A lane that would start past both limits and that no turn needs: none is started (issue 786).
#[derive(Debug)]
pub(crate) struct NoPlace;

impl std::fmt::Display for NoPlace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no lane place is free: every lane runs work")
    }
}

impl std::error::Error for NoPlace {}

impl NoPlace {
    /// Whether `error` is this refusal, as a lane's start returns it.
    pub(crate) fn is(error: &io::Error) -> bool {
        error.get_ref().is_some_and(|inner| inner.is::<NoPlace>())
    }

    pub(crate) fn error() -> io::Error {
        io::Error::other(NoPlace)
    }
}

/// A lane's refusal of a claim because the tool's login changed since it started
/// ([`LOGIN_CHANGED`]): the lane has left, and nothing of the attempt reached the tool. Told by
/// its type alone, never by an error's kind: a permission error on the lane's socket is no
/// changed login (issue 854).
#[derive(Debug)]
pub(crate) struct LoginChanged(String);

impl std::fmt::Display for LoginChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LoginChanged {}

impl LoginChanged {
    /// Whether `error` is this refusal, as a lane's answer returns it.
    pub(crate) fn is(error: &io::Error) -> bool {
        error
            .get_ref()
            .is_some_and(|inner| inner.is::<LoginChanged>())
    }
}


pub(crate) use endpoint::{Endpoint, once_more, start_once_more};
#[cfg(test)]
use endpoint::{replied, said_it_goes};
#[cfg(test)]
pub(crate) use room::Held;
#[cfg(test)]
use room::{Start, make_room, shed};
pub(crate) use room::{HELD_LOOK, Holding, held, lanes_in, watch_pressure};

#[cfg(test)]
mod tests;
