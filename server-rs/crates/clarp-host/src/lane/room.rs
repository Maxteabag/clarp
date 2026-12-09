use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use clarp_shim::lane::Status;

use super::endpoint::Endpoint;
use super::{
    Free, Memory, Mode, ROOM_RETIRE_WAIT, RPC_TIMEOUT, Room, Settings, Tool, gate, owners,
};

pub(super) fn make_room(run: &Path, own: &Endpoint, room: Room, needed: bool) -> Option<gate::Admission> {
    Start::look(run, own, room).finish(needed)
}

/// A start's look at the lanes, made once it was counted at the gate.
pub(super) struct Start<'a> {
    own: &'a Endpoint,
    room: Room,
    look: gate::Look,
    looked: Looked,
    /// What the new lane counts at.
    new: u64,
}

impl<'a> Start<'a> {
    /// Counts the start at the gate (his start ahead of the agents' own from now), then looks
    /// at every lane of `run`.
    pub(super) fn look(run: &Path, own: &'a Endpoint, room: Room) -> Self {
        let for_owner = own.agent().is_some_and(|agent| owners(run, agent));
        let new = own.tool.typical_bytes();
        let look = gate::of(run).look(for_owner.then_some(new));
        let looked = idle_in_order(run, &own.socket, for_owner);
        // What lanes started moments ago will still take is not free, whatever the machine says
        // now.
        let room = Room {
            free: room.free.map(|free| Free {
                available: free.available.saturating_sub(looked.growing),
                ..free
            }),
            ..room
        };
        Self {
            own,
            room,
            look,
            looked,
            new,
        }
    }

    /// Chooses, asks, and settles: the admission of the new lane, or `None`.
    pub(super) fn finish(self, needed: bool) -> Option<gate::Admission> {
        let Self {
            own,
            room,
            mut look,
            looked,
            new,
        } = self;
        // The new lane counted among what was looked at.
        let live = looked.lanes.len() + 1;
        let start = looked.held.saturating_add(new);
        // The limits with `live` lanes holding `held`, and the lanes still to come beside them.
        let fits = |live: usize, held: u64, coming: gate::Coming| {
            room.fits(
                live + coming.count,
                held.saturating_add(coming.bytes),
                new.saturating_add(coming.bytes),
                start.saturating_sub(held),
            )
        };
        let Looked { lanes, idle, .. } = looked;
        let planned = look.choose(&lanes, |seen| {
            // Lanes counted that have left since, for any start, no longer count.
            let live = live - seen.since.left;
            let held = start.saturating_sub(seen.since.freed);
            let coming = seen.coming();
            // A lane another start chose, or that has gone since it was looked at, is no place.
            let mut idle: Vec<Leaving> = idle
                .into_iter()
                .filter(|leaving| seen.free(&leaving.lane.socket, leaving.seen))
                .collect();
            let wanted = new.saturating_add(seen.ahead.bytes);
            let within = |live: usize, held: u64| fits(live, held, coming);
            let Some(plan) = to_leave(&idle, live, held, wanted, &within, needed) else {
                return (None, Vec::new());
            };
            let chosen: Vec<Leaving> = idle.drain(..plan.leaving()).collect();
            let rest_codex: Vec<(Endpoint, gate::Instance)> = idle
                .into_iter()
                .filter(|leaving| leaving.lane.tool == Tool::Codex)
                .map(|leaving| (leaving.lane, leaving.seen))
                .collect();
            let marks = chosen
                .iter()
                .map(|leaving| (leaving.lane.socket.clone(), leaving.seen))
                .collect();
            (Some((plan, chosen, rest_codex)), marks)
        });
        let ownership = (own.socket.as_path(), new);
        let Some((plan, chosen, rest_codex)) = planned else {
            return look.settle(&lanes, &[], |_, _| false, ownership, needed);
        };
        // Only a lane that left counts as a place: one that said it goes, or whose socket went
        // after it was asked. One that refused (a turn claimed it), said nothing, or had gone
        // before the ask, counts as it was. Optional starts bound each ask to ROOM_RETIRE_WAIT
        // so a hung idle lane never delays cold fallback by RPC_TIMEOUT (issue #908).
        let retire_wait = if needed {
            RPC_TIMEOUT
        } else {
            ROOM_RETIRE_WAIT
        };
        let (mut left, mut paid) = (0usize, 0u64);
        let mut asked = Vec::with_capacity(chosen.len());
        for leaving in &chosen {
            let went = leaving.lane.asked_to_leave(leaving.seen, retire_wait);
            if went {
                left += 1;
                paid = paid.saturating_add(pays(&leaving.lane, leaving.memory));
            }
            asked.push((leaving.lane.socket.clone(), leaving.seen, went));
        }
        let admitted = look.settle(
            &lanes,
            &asked,
            |since, ahead| match plan {
                // Within the limits only, as they are now: the lanes that left, its own among
                // them, and the lanes other starts were let start meanwhile. A plan that needed
                // more of them to leave never turns into one that pays.
                Plan::Fits(_) | Plan::Toward(_) => fits(
                    live - since.left,
                    start.saturating_sub(since.freed),
                    ahead.and(since.starting),
                ),
                Plan::Paid(_) => left > 0 && paid >= new.saturating_add(ahead.bytes),
            },
            ownership,
            needed,
        );
        if matches!(plan, Plan::Paid(_)) && admitted.is_some() {
            eprintln!(
                "clarp-host: over the lanes' limits, {left} idle lane(s) left to make room for the {} lane of {}",
                own.tool.name(),
                own.agent().unwrap_or("an agent"),
            );
        }
        // In auto mode, also trim excess idle Codex lanes beyond `max_idle_codex` (longest idle
        // first, helper lanes before owner lanes) so idle app-servers don't accumulate in RAM/swap.
        if admitted.is_some()
            && let Some(cap) = room.max_idle_codex
            && rest_codex.len() > cap
        {
            let mut surplus = rest_codex.len() - cap;
            for (lane, seen) in rest_codex {
                if surplus == 0 {
                    break;
                }
                if lane.asked_to_leave(seen, ROOM_RETIRE_WAIT) {
                    surplus -= 1;
                }
            }
        }
        admitted
    }
}

/// How idle lanes make room for a new one ([`to_leave`]): how many of them, in order, leave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    /// The fewest after which every limit holds.
    Fits(usize),
    /// No count of them brings the lanes within the limits: the fewest that pay for the new lane
    /// ([`pays`]), whose place it takes.
    Paid(usize),
    /// A `needed` lane where no count fits: every one, toward the limits.
    Toward(usize),
}

impl Plan {
    fn leaving(self) -> usize {
        match self {
            Self::Fits(count) | Self::Paid(count) | Self::Toward(count) => count,
        }
    }
}

/// How many of `idle`, in order, leave for a new lane of `new` bytes, with `live` lanes holding
/// `held` bytes, the new one counted. Every count is tried for the limits (`fits`) first, and
/// the fewest that fits is taken: fewer leave for nothing. Only where none fits, not even all of
/// them, does the new lane take the place of the fewest that pay for it, and a `needed` lane
/// (which starts anyway) sends them all away instead. `None`: the lane does not start.
fn to_leave(
    idle: &[Leaving],
    live: usize,
    held: u64,
    new: u64,
    fits: &impl Fn(usize, u64) -> bool,
    needed: bool,
) -> Option<Plan> {
    let (mut would_live, mut would_hold) = (live, held);
    let (mut paid, mut pays_at) = (0u64, None);
    for (count, leaving) in idle.iter().enumerate() {
        if fits(would_live, would_hold) {
            return Some(Plan::Fits(count));
        }
        would_live -= 1;
        would_hold = would_hold.saturating_sub(leaving.memory);
        paid = paid.saturating_add(pays(&leaving.lane, leaving.memory));
        if pays_at.is_none() && paid >= new {
            pays_at = Some(count + 1);
        }
    }
    let all = idle.len();
    if fits(would_live, would_hold) {
        Some(Plan::Fits(all))
    } else if needed {
        Some(Plan::Toward(all))
    } else {
        pays_at.map(Plan::Paid)
    }
}

/// What an idle lane that leaves pays toward a new one: what it weighed, and never less than a
/// new lane of its own tool counts at, so a lane makes room for one like it.
fn pays(lane: &Endpoint, weighed: u64) -> u64 {
    weighed.max(lane.tool.typical_bytes())
}

/// An idle lane that may be asked to leave.
struct Leaving {
    /// It is the owner's.
    his: bool,
    idle_ms: u64,
    /// What it weighed.
    memory: u64,
    lane: Endpoint,
    /// The instance of it that was looked at, and is the only one asked.
    seen: gate::Instance,
}

/// The lanes of a run folder as one start looked at them.
struct Looked {
    /// Every lane that answered, as counted.
    lanes: Vec<gate::Counted>,
    /// What they weigh together.
    held: u64,
    /// What those started moments ago may still grow by.
    growing: u64,
    /// The idle ones that may leave, in the order they leave.
    idle: Vec<Leaving>,
}

/// How long after its start a lane is still taken to grow: Codex loads the conversation on its
/// first turn, which a weighing before it does not show.
const YOUNG: Duration = Duration::from_secs(60);

/// What a lane that has not weighed itself yet, or is younger than [`YOUNG`], may still grow to:
/// its tool's typical size beyond what it said, never below 0. Counted against what the machine
/// has free, so a burst of starts, each reading the same free memory, cannot overshoot the reserve
/// (review of 25 Nov 2026).
fn still_to_grow(lane: &Endpoint, state: &Status) -> u64 {
    let said = state.memory_bytes.unwrap_or(0);
    let young = std::fs::metadata(&lane.socket)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|made| made.elapsed().ok())
        .is_none_or(|age| age < YOUNG);
    if said == 0 || young {
        lane.tool.typical_bytes().saturating_sub(said)
    } else {
        0
    }
}

/// The lanes of the run folder but `skip`: each that answers, what they weigh together, and of
/// them the idle ones that may leave, in the order they leave (the owner's rule of 25 Nov 2026):
/// the agents' own first, then his, each longest idle first. His are among them only `for_owner`.
/// One whose socket file changed while it was asked counts, and is not asked to leave: which lane
/// answered is not known.
fn idle_in_order(run: &Path, skip: &Path, for_owner: bool) -> Looked {
    let mut looked = Looked {
        lanes: Vec::new(),
        held: 0,
        growing: 0,
        idle: Vec::new(),
    };
    for (lane, state, seen) in answering(run, skip) {
        let memory = weight(&lane, &state);
        looked.lanes.push(gate::Counted {
            socket: lane.socket.clone(),
            seen,
            bytes: memory,
        });
        looked.held = looked.held.saturating_add(memory);
        looked.growing = looked.growing.saturating_add(still_to_grow(&lane, &state));
        if let Some(seen) = seen
            && state.claim.is_none()
            && state.available
        {
            let his = lane.agent().is_some_and(|agent| owners(run, agent));
            if for_owner || !his {
                looked.idle.push(Leaving {
                    his,
                    idle_ms: state.idle_ms,
                    memory,
                    lane,
                    seen,
                });
            }
        }
    }
    looked
        .idle
        .sort_by_key(|leaving| (leaving.his, std::cmp::Reverse(leaving.idle_ms)));
    looked
}

/// In auto, sheds idle lanes whenever free memory is below the reserve, total live lanes or
/// bytes exceed the configured limits, or idle Codex lanes exceed [`CODEX_IDLE_MAX`]. Idle lanes
/// leave in eviction order (the agents' own, then the owner's, each longest idle first). A lane
/// that runs work never leaves. Returns how many left. Blocking.
pub(crate) fn shed(run: &Path, settings: &Settings, memory: Option<Memory>) -> usize {
    let Some(memory) = memory.filter(|_| settings.mode == Mode::Auto) else {
        return 0;
    };
    let room = settings.room_with(Some(memory));
    let reserve = settings.reserve_of(memory);
    let looked = idle_in_order(run, Path::new(""), true);
    let mut live = looked.lanes.len();
    let mut held = looked.held;
    let idle = looked.idle;
    let mut idle_codex = idle
        .iter()
        .filter(|leaving| leaving.lane.tool == Tool::Codex)
        .count();
    let max_idle_codex = room.max_idle_codex.unwrap_or(usize::MAX);
    let needs_shed = |live: usize, held: u64, freed: u64, idle_codex: usize| {
        memory.available.saturating_add(freed) < reserve
            || live > room.most
            || held > room.budget
            || idle_codex > max_idle_codex
    };
    if !needs_shed(live, held, 0, idle_codex) {
        return 0;
    }
    let (mut freed, mut left) = (0u64, 0usize);
    for leaving in idle {
        if !needs_shed(live, held, freed, idle_codex) {
            break;
        }
        // If only the idle Codex cap is exceeded, only retire Codex lanes.
        let only_codex_cap = memory.available.saturating_add(freed) >= reserve
            && live <= room.most
            && held <= room.budget;
        if only_codex_cap && leaving.lane.tool != Tool::Codex {
            continue;
        }
        if leaving.lane.asked_to_leave(leaving.seen, ROOM_RETIRE_WAIT) {
            freed = freed.saturating_add(leaving.memory);
            live = live.saturating_sub(1);
            held = held.saturating_sub(leaving.memory);
            if leaving.lane.tool == Tool::Codex {
                idle_codex = idle_codex.saturating_sub(1);
            }
            left += 1;
        }
    }
    left
}

/// The kernel's memory pressure as a trigger (`/proc/pressure/memory`): told when tasks waited
/// for memory 10% of two seconds, the shortest window a process that is not root may ask for.
const PRESSURE: &[u8] = b"some 200000 2000000\0";

/// Sheds idle lanes when the kernel says memory is short: a lane that starts makes its own room,
/// but between starts a machine can run short with nothing starting. Its own thread waits on the
/// kernel's trigger, never a timer. Where the kernel has no pressure file or refuses the trigger,
/// it says so once and ends: lanes still keep within the reserve at each start. Blocking.
pub(crate) fn watch_pressure(run: &Path) {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use std::os::fd::AsFd;
    let opened = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/proc/pressure/memory")
        .and_then(|mut file| file.write_all(PRESSURE).map(|()| file));
    let trigger = match opened {
        Ok(trigger) => trigger,
        Err(why) => {
            eprintln!(
                "clarp-host: lanes are not told of memory pressure ({why}); they keep within the reserve as they start"
            );
            return;
        }
    };
    loop {
        let mut told = [PollFd::new(trigger.as_fd(), PollFlags::POLLPRI)];
        match poll(&mut told, PollTimeout::NONE) {
            Ok(_) => {}
            Err(nix::errno::Errno::EINTR) => continue,
            Err(why) => {
                eprintln!("clarp-host: the memory pressure trigger failed: {why}");
                return;
            }
        }
        let said = told[0].revents().unwrap_or(PollFlags::empty());
        if said.intersects(PollFlags::POLLERR | PollFlags::POLLNVAL) {
            eprintln!("clarp-host: the memory pressure trigger ended ({said:?})");
            return;
        }
        let left = shed(run, &Settings::read(), Memory::read());
        if left > 0 {
            eprintln!("clarp-host: memory was short: {left} idle lane(s) asked to leave");
        }
    }
}

/// Every lane in the run folder but `skip` that answers what it is, with its answer and the
/// instance that answered. A socket nothing answers on (a lane that has left) is passed over.
pub(super) fn answering(run: &Path, skip: &Path) -> Vec<(Endpoint, Status, Option<gate::Instance>)> {
    lanes_in(run)
        .into_iter()
        .filter(|lane| lane.socket != skip)
        // Asked, not locked: taking another lane's owner lock, even for a moment, could make
        // a lane of that agent that starts in that moment fail (review of 23 Nov 2026).
        .filter_map(|lane| {
            let (state, seen) = lane.inspect_seen().ok()?;
            Some((lane, state, seen))
        })
        .collect()
}

/// The lanes whose sockets are in the run folder, by their names. Blocking.
pub(crate) fn lanes_in(run: &Path) -> Vec<Endpoint> {
    let Ok(entries) = std::fs::read_dir(run) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| Endpoint::found(entry.path()))
        .collect()
}

/// What a lane counts at in the memory budget: what it weighed itself. A weight that is not
/// there, or is nothing, is no reading: the lane counts at its tool's typical size, never at 0,
/// so the budget bounds the lanes even where `/proc` cannot be read (review of 25 Nov 2026).
fn weight(lane: &Endpoint, state: &Status) -> u64 {
    state
        .memory_bytes
        .filter(|bytes| *bytes > 0)
        .unwrap_or_else(|| lane.tool.typical_bytes())
}

/// What the lanes of one tool hold now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Held {
    /// Lanes that run, busy or idle.
    pub lanes: usize,
    /// Of them, those that hold a turn or work that may continue.
    pub busy: usize,
    /// What they hold together, counted as the memory budget counts them.
    pub bytes: u64,
}

/// What this Host's lanes hold now, and how many of them did not answer in time.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Holding {
    /// Per tool, in the order of [`Tool::ALL`].
    pub tools: [Held; Tool::ALL.len()],
    /// Lanes that were asked and had not answered by the deadline: not counted in `tools`.
    pub unanswered: usize,
}

/// How long `/lane-settings` waits for the lanes' answers, all of them together: they are asked at
/// once, so one lane that hangs, or many, never holds a settings screen longer than this.
pub(crate) const HELD_LOOK: Duration = Duration::from_secs(2);

/// What the lanes of `lanes` hold now: each is asked its state, all at once and within
/// `deadline`, and counts at what it weighed itself in its own process, as when room is made. No
/// lane is started for it, and the Host reads no `/proc`. A lane nothing answers for (it has
/// left) is not counted; one that has not answered by the deadline is counted as unanswered.
pub(crate) async fn held(lanes: Vec<Endpoint>, deadline: tokio::time::Instant) -> Holding {
    let mut asked = tokio::task::JoinSet::new();
    for lane in lanes {
        asked.spawn(async move {
            let state = tokio::time::timeout_at(deadline, lane.inspect_async()).await;
            (lane, state)
        });
    }
    let mut holding = Holding::default();
    while let Some(joined) = asked.join_next().await {
        let Ok((lane, state)) = joined else {
            continue;
        };
        let state = match state {
            Ok(Ok(state)) => state,
            Ok(Err(_)) => continue,
            Err(_) => {
                holding.unanswered += 1;
                continue;
            }
        };
        let Some(at) = Tool::ALL.iter().position(|tool| *tool == lane.tool) else {
            continue;
        };
        let tool = &mut holding.tools[at];
        tool.lanes += 1;
        if state.claim.is_some() || !state.available {
            tool.busy += 1;
        }
        tool.bytes = tool.bytes.saturating_add(weight(&lane, &state));
    }
    holding
}

