//! The hub: every change the Host tells its clients about is numbered here and fanned out.
//!
//! An event is a wake-up, not the data: it says that something changed, and the client asks what.
//! That is why the hub may forget. It keeps the last few minutes so that a client that drops for
//! a moment misses nothing; a client that was away for longer, or across a restart of the Host,
//! is told to look at everything again, and the conversations themselves tell it what is new.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use axum::body::Bytes;
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::fleet::Directory;
use crate::modules::{Module, ModulesConfig};

/// How long an event is kept for clients that reconnect.
const KEEP_MS: i64 = 5 * 60 * 1000;
const KEEP_MAX: usize = 20_000;
/// How far a listening client may fall behind before it is cut off and has to reconnect.
const BEHIND_MAX: usize = 4_096;
/// How many ended turns wait at most for the experience watcher to take them, the newest kept.
const TURN_ENDS_MAX: usize = 4_096;

/// Event kinds handled by SSE preview folding and reconnect catch-up without JSON re-parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewKind {
    TranscriptUpdated,
    AgentActivity,
    AgentState,
}

/// Pre-extracted metadata for SSE preview folding and catch-up compaction, avoiding per-client
/// JSON re-parsing.
#[derive(Debug, Clone)]
pub struct PreviewMeta {
    pub kind: PreviewKind,
    pub has_client_msg_id: bool,
    pub session: String,
    pub agent_id: String,
}

/// An event as it was sent: its number, its JSON, and its pre-framed SSE wire bytes, written
/// once for every connected subscriber.
#[derive(Debug)]
pub struct Published {
    pub id: u64,
    pub id_str: Arc<str>,
    pub at_ms: i64,
    pub json: Arc<str>,
    pub sse_frame: Bytes,
    pub preview: Option<PreviewMeta>,
    pub is_ring: bool,
    pub has_rows_from: bool,
    /// Optional product module owning this event, or `None` for core events that always stream.
    pub module: Option<Module>,
}

const fn module_bit(module: Module) -> u32 {
    1u32 << (module as u32)
}

/// O(1) bitmask filter of optional modules excluded from an SSE `/events` stream.
///
/// Always-on core modules (`chats`, `core`, `settings`) and untagged core events
/// (`agent`, `message`, `turn`, `artifact`, `decision`, `update`) are never suppressed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModuleFilter {
    excluded_mask: u32,
}

impl ModuleFilter {
    /// Combines Host-wide disabled modules from `[modules]` with optional per-stream
    /// `?exclude_modules=` query tokens. Unknown tokens are ignored and core modules are never
    /// excluded.
    pub fn from_host_and_query(modules: &ModulesConfig, exclude_modules: Option<&str>) -> Self {
        let mut excluded_mask = 0u32;
        for module in Module::ALL {
            if !module.is_core() && !modules.is_enabled(module) {
                excluded_mask |= module_bit(module);
            }
        }
        if let Some(raw) = exclude_modules {
            for token in raw.split(',') {
                if let Some(module) = Module::parse(token)
                    && !module.is_core()
                {
                    excluded_mask |= module_bit(module);
                }
            }
        }
        Self { excluded_mask }
    }

    /// True when no optional modules are excluded (100% pass-through fast path).
    pub const fn is_pass_through(self) -> bool {
        self.excluded_mask == 0
    }

    /// True when an event with this optional module classification should be delivered on the wire.
    pub const fn allows(self, module: Option<Module>) -> bool {
        if self.excluded_mask == 0 {
            return true;
        }
        match module {
            None => true,
            Some(module) => (self.excluded_mask & module_bit(module)) == 0,
        }
    }
}

/// Classifies an SSE event's owning optional [`Module`], returning `None` for core events
/// (`agent`, `message`, `turn`, `artifact`, `decision`, `update`, settings, notifications) that
/// must always be delivered over `/events`.
pub fn event_module(event: &Value) -> Option<Module> {
    let kind = event["type"].as_str().unwrap_or("");
    match kind {
        "agent-ring" | "group-call" => Some(Module::Calls),
        k if k.starts_with("agent_live.") || k.starts_with("call-") || k.starts_with("call_") => {
            Some(Module::Calls)
        }
        "audio" | "tts-error" => Some(Module::Voice),
        "orchestrator-decision" => Some(Module::Oracle),
        k if k.starts_with("oracle_v2.")
            || k.starts_with("oracle-")
            || k.starts_with("oracle_") =>
        {
            Some(Module::Oracle)
        }
        "goal-updated" | "task-plan-updated" => Some(Module::Goals),
        k if k.starts_with("goal-") || k.starts_with("goal_") => Some(Module::Goals),
        k if k.starts_with("team-") || k.starts_with("teams-") || k.starts_with("team_") => {
            Some(Module::Teams)
        }
        k if k.starts_with("story-") || k.starts_with("stories-") || k.starts_with("story_") => {
            Some(Module::Stories)
        }
        k if k.starts_with("dashboard-")
            || k.starts_with("dashboards-")
            || k.starts_with("dashboard_") =>
        {
            Some(Module::Dashboards)
        }
        k if k.starts_with("intention-")
            || k.starts_with("intentions-")
            || k.starts_with("intention_") =>
        {
            Some(Module::Intentions)
        }
        k if k.starts_with("janitor-")
            || k.starts_with("janitors-")
            || k.starts_with("janitor_") =>
        {
            Some(Module::Janitors)
        }
        k if k.starts_with("podcast-")
            || k.starts_with("podcasts-")
            || k.starts_with("podcast_") =>
        {
            Some(Module::Podcasts)
        }
        k if k.starts_with("meeting-")
            || k.starts_with("meetings-")
            || k.starts_with("meeting_") =>
        {
            Some(Module::Meetings)
        }
        k if k.starts_with("car-mode-")
            || k.starts_with("car_mode-")
            || k.starts_with("car_mode_") =>
        {
            Some(Module::CarMode)
        }
        k if k.starts_with("watch-") || k.starts_with("watch_") => Some(Module::Watch),
        k if k.starts_with("flic-") || k.starts_with("flic_") => Some(Module::Flic),
        "agent-roster" => {
            let sub = event["kind"].as_str().unwrap_or("");
            match sub {
                "janitor-changed" | "janitor-attention" => Some(Module::Janitors),
                k if k.starts_with("janitor-") => Some(Module::Janitors),
                "voice-changed" | "voice-profile" | "voice-migrated" => Some(Module::Voice),
                k if k.starts_with("voice-") => Some(Module::Voice),
                k if k.starts_with("team-") || k.starts_with("teams-") => Some(Module::Teams),
                k if k.starts_with("story-") || k.starts_with("stories-") => Some(Module::Stories),
                k if k.starts_with("dashboard-") || k.starts_with("dashboards-") => {
                    Some(Module::Dashboards)
                }
                k if k.starts_with("intention-") || k.starts_with("intentions-") => {
                    Some(Module::Intentions)
                }
                _ => None,
            }
        }
        "artifact-updated" => {
            let sub = event["artifact_type"]
                .as_str()
                .or_else(|| event["kind"].as_str())
                .unwrap_or("");
            match sub {
                "story" => Some(Module::Stories),
                "dashboard" => Some(Module::Dashboards),
                "podcast" => Some(Module::Podcasts),
                _ => None,
            }
        }
        _ => None,
    }
}

fn empty_id_str() -> Arc<str> {
    static EMPTY: OnceLock<Arc<str>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::from("")))
}

fn format_id_str(id: u64) -> Arc<str> {
    if id == 0 {
        empty_id_str()
    } else {
        Arc::from(id.to_string())
    }
}

/// Formats an SSE event frame (`data: ...\n[id: ...\n]\n`) once into shared `Bytes`.
pub(crate) fn format_sse_frame(data: &str, id: &str) -> Bytes {
    let id_extra = if id.is_empty() { 0 } else { 4 + id.len() + 1 };
    if !data.bytes().any(|b| b == b'\n' || b == b'\r') {
        let mut buf = Vec::with_capacity(6 + data.len() + 1 + id_extra + 1);
        buf.extend_from_slice(b"data: ");
        buf.extend_from_slice(data.as_bytes());
        buf.push(b'\n');
        if !id.is_empty() {
            buf.extend_from_slice(b"id: ");
            buf.extend_from_slice(id.as_bytes());
            buf.push(b'\n');
        }
        buf.push(b'\n');
        return Bytes::from(buf);
    }
    let mut buf = Vec::with_capacity(6 + data.len() + 16 + id_extra);
    let mut rest = data;
    loop {
        if let Some(pos) = rest.find(['\r', '\n']) {
            let (line, tail) = rest.split_at(pos);
            buf.extend_from_slice(b"data: ");
            buf.extend_from_slice(line.as_bytes());
            buf.push(b'\n');
            rest = if let Some(after) = tail.strip_prefix("\r\n") {
                after
            } else {
                &tail[1..]
            };
        } else {
            buf.extend_from_slice(b"data: ");
            buf.extend_from_slice(rest.as_bytes());
            buf.push(b'\n');
            break;
        }
    }
    if !id.is_empty() {
        buf.extend_from_slice(b"id: ");
        buf.extend_from_slice(id.as_bytes());
        buf.push(b'\n');
    }
    buf.push(b'\n');
    Bytes::from(buf)
}

fn extract_meta(event: &Value) -> (Option<PreviewMeta>, bool, bool, Option<Module>) {
    let kind = event["type"].as_str().unwrap_or("");
    let is_ring = kind == "agent-ring";
    let has_rows_from = event.get("rows_from").is_some();
    let module = event_module(event);
    let preview_kind = match kind {
        "transcript-updated" => Some(PreviewKind::TranscriptUpdated),
        "agent-activity" => Some(PreviewKind::AgentActivity),
        "agent-state" => Some(PreviewKind::AgentState),
        _ => None,
    };
    let preview = preview_kind.map(|kind| PreviewMeta {
        kind,
        has_client_msg_id: event.get("client_msg_id").is_some_and(|v| !v.is_null()),
        session: event["session"].as_str().unwrap_or_default().to_owned(),
        agent_id: event["agent_id"].as_str().unwrap_or_default().to_owned(),
    });
    (preview, is_ring, has_rows_from, module)
}

impl Published {
    pub fn from_value(id: u64, at_ms: i64, event: &Value) -> Self {
        let (preview, is_ring, has_rows_from, module) = extract_meta(event);
        let id_str = format_id_str(id);
        let json = event.to_string();
        let sse_frame = format_sse_frame(&json, &id_str);
        Self {
            id,
            id_str,
            at_ms,
            json: Arc::from(json),
            sse_frame,
            preview,
            is_ring,
            has_rows_from,
            module,
        }
    }
}

struct Recent {
    /// The first number this run of the Host gave out: a number below it is an earlier run's.
    first_id: u64,
    next_id: u64,
    events: VecDeque<Arc<Published>>,
    reservation_pending: bool,
}

/// Where a connection takes up the events after the last one it was sent (feature
/// `compact_resume`, issue 882): the kept events after it, the receiver for everything from
/// here on, with no gap and no repeat between them, and whether the kept events reach back to
/// it (`truncated` when they do not, or when the number is another run's).
pub struct Resumed {
    pub missed: Vec<Arc<Published>>,
    pub live: broadcast::Receiver<Arc<Published>>,
    pub truncated: bool,
    /// The number of the newest event given out: where a connection that was given nothing
    /// stands.
    pub head: u64,
}

/// Extracts the UTF-8 JSON slice inside a pre-framed SSE `data: <json>\n\n` buffer.
fn frame_json(frame: &Bytes) -> &str {
    let trimmed = frame
        .strip_prefix(b"data: ")
        .and_then(|rest| rest.strip_suffix(b"\n\n"))
        .unwrap_or(frame.as_ref());
    std::str::from_utf8(trimmed).unwrap_or("")
}

/// Serializes a JSON value directly into a single-allocation SSE frame (`data: <json>\n\n`).
fn format_sse_value_frame(value: &Value) -> Bytes {
    let mut buf = Vec::with_capacity(256);
    buf.extend_from_slice(b"data: ");
    if serde_json::to_writer(&mut buf, value).is_err() {
        return Bytes::from_static(b"data: null\n\n");
    }
    if buf[6..].iter().any(|&b| b == b'\n' || b == b'\r') {
        let json = std::str::from_utf8(&buf[6..]).unwrap_or("null");
        return format_sse_frame(json, "");
    }
    buf.extend_from_slice(b"\n\n");
    Bytes::from(buf)
}

/// What an agent's turn shows right now, as it is sent to those who asked to be shown
/// (`/events?live=`, `docs/live-items.md`). It has no number and is never kept: a client that
/// missed some asks for all of it (`GET /live`).
#[derive(Debug)]
pub struct Shown {
    pub session: String,
    pub agent_id: String,
    /// The event whole, for a connection that follows this agent (and `explain.rs`).
    pub whole: String,
    /// The event whole, pre-framed for SSE, for a connection that follows this agent.
    pub whole_frame: Bytes,
    /// The same with only what a list of agents shows of it: the status line and the turn.
    /// `None` when it has nothing of that: a connection that does not follow the agent is
    /// sent nothing then.
    pub summary_frame: Option<Bytes>,
    /// The same with its `turn` ops alone: what a stream that shows previews is sent of a chat
    /// it does not show whole (feature `events_chat_previews`). `None` when it has none.
    pub turns_frame: Option<Bytes>,
}

impl Shown {
    /// What a connection is sent of it. `wanted` are the sessions and agents it follows,
    /// with `*` for every one.
    pub fn for_one(&self, wanted: &HashSet<String>) -> Option<&str> {
        let named = |name: &String| !name.is_empty() && wanted.contains(name);
        if wanted.contains("*") || named(&self.session) || named(&self.agent_id) {
            Some(&self.whole)
        } else {
            self.summary_frame.as_ref().map(frame_json)
        }
    }

    /// Pre-framed SSE bytes for [`Self::for_one`], zero-allocation per subscriber.
    pub fn for_one_frame(&self, wanted: &HashSet<String>) -> Option<Bytes> {
        let named = |name: &String| !name.is_empty() && wanted.contains(name);
        if wanted.contains("*") || named(&self.session) || named(&self.agent_id) {
            Some(self.whole_frame.clone())
        } else {
            self.summary_frame.clone()
        }
    }

    /// What a stream that shows previews is sent of it: all of it where it shows the chat
    /// whole, else its `turn` ops alone; its status lines go into the chat's preview.
    pub fn for_previews(&self, whole: bool) -> Option<&str> {
        if whole {
            Some(&self.whole)
        } else {
            self.turns_frame.as_ref().map(frame_json)
        }
    }

    /// Pre-framed SSE bytes for [`Self::for_previews`], zero-allocation per subscriber.
    pub fn for_previews_frame(&self, whole: bool) -> Option<Bytes> {
        if whole {
            Some(self.whole_frame.clone())
        } else {
            self.turns_frame.clone()
        }
    }
}

pub struct Hub {
    pub capture: Option<Arc<crate::diagnostics::Capture>>,
    recent: Mutex<Recent>,
    live: broadcast::Sender<Arc<Published>>,
    /// What agents' turns show as they run, for the connections that asked for it.
    shown: broadcast::Sender<Arc<Shown>>,
    /// The rows each recent `transcript-updated` stands for, read once for every connection that
    /// asked for them (`rows=1`, feature `events_rows`).
    pub carried: crate::carried::Reads,
    /// The open streams whose followed chats may be changed (feature `events_live_change`).
    pub streams: Arc<crate::live_change::Streams>,
    /// The name of this run of the Host for those who watch a turn.
    epoch: String,
    /// How many requests of each agent wait for the user: what the apps' badge counts.
    waiting: Mutex<BTreeMap<String, usize>>,
    /// What each agent's turn shows now, for who follows every agent inside this Host (the
    /// chip a phone shows of the fleet): the status alone, never what the turn wrote.
    statuses: broadcast::Sender<Arc<Value>>,
    /// Counts the changes of what waits for the user: who watches it wakes with each.
    badge: tokio::sync::watch::Sender<u64>,
    /// What adds an agent's profile to the roster's events about it (feature
    /// `voice_profile`), once the Host has its speaker and its ears.
    pub profiles: crate::profile::Slot,
    /// A queue event resolves names when it is published. The fleet owns the roster.
    queue_roster: OnceLock<Weak<watch::Receiver<Arc<Directory>>>>,
    /// The turns that ended, as their agents judged them, until the experience watcher takes
    /// them.
    turn_ends: Mutex<VecDeque<crate::experience_watch::Ended>>,
    /// The Host is stopping: every event stream ends now, so that its apps reconnect to the
    /// Host that follows at once rather than when this process is gone (issue 880).
    closing: watch::Sender<bool>,
    /// What every event stream is sent as its last frame when the Host stops (`host-updating`,
    /// feature `agent_availability`).
    farewell: Mutex<Option<Arc<str>>>,
    /// When this run of the Host started.
    started_ms: i64,
    /// The agents whose status or queue moved since availability was last looked at, and the
    /// way to wake whoever looks (`crate::availability::run`).
    availability_moved: Mutex<HashSet<String>>,
    availability_woken: tokio::sync::Notify,
    /// The same account observation serves both agent reads and live availability.
    pub(crate) availability_quota: watch::Sender<Arc<crate::quota::Rows>>,
    /// The numbers its events may have, reserved on disk (`Reserved`); none for a hub of a test.
    reserved: Option<Arc<Reserved>>,
    /// The initial reservation is written beside the start. Until it is ready,
    /// numbered events are kept in the usual recent history without being sent.
    event_numbers_ready: watch::Sender<bool>,
    /// Monotonic counter bumped on every published event or ended turn for lock-free cache probes.
    activity_seq: AtomicU64,
    /// Latest event or turn-end timestamp observed by this Hub.
    last_activity_ms: AtomicI64,
}

impl Hub {
    /// A hub whose numbers start above every number a hub started earlier gave out: the time
    /// leads, so a restart never reuses one.
    pub fn new(now_ms: i64) -> Self {
        let (live, _) = broadcast::channel(BEHIND_MAX);
        let (shown, _) = broadcast::channel(BEHIND_MAX);
        let (statuses, _) = broadcast::channel(BEHIND_MAX);
        let (badge, _) = tokio::sync::watch::channel(0);
        let (closing, _) = watch::channel(false);
        let seconds = u64::try_from(now_ms / 1_000).unwrap_or(0);
        Self {
            capture: None,
            carried: crate::carried::Reads::default(),
            streams: Arc::default(),
            shown,
            statuses,
            badge,
            // The moment it started names a run: no two runs of a Host start in one. Twelve
            // hex signs, as the Python Host's name of a run has.
            epoch: format!("{now_ms:012x}"),
            recent: Mutex::new(Recent {
                first_id: (seconds << 20).max(1),
                next_id: (seconds << 20).max(1),
                events: VecDeque::new(),
                reservation_pending: false,
            }),
            live,
            waiting: Mutex::new(BTreeMap::new()),
            profiles: crate::profile::Slot::new(),
            queue_roster: OnceLock::new(),
            turn_ends: Mutex::new(VecDeque::new()),
            closing,
            farewell: Mutex::new(None),
            started_ms: now_ms,
            availability_moved: Mutex::default(),
            availability_woken: tokio::sync::Notify::new(),
            availability_quota: watch::Sender::new(Arc::new(crate::quota::Rows::unasked())),
            reserved: None,
            event_numbers_ready: watch::Sender::new(true),
            activity_seq: AtomicU64::new(0),
            last_activity_ms: AtomicI64::new(0),
        }
    }

    /// Reads the previous run's reservation. Its successor is written separately
    /// by reserve_at_start, beside authenticated reads.
    #[must_use]
    pub fn preparing_reservation(self, path: std::path::PathBuf) -> Self {
        self.preparing_in_blocks(path, BLOCK)
    }

    fn preparing_in_blocks(mut self, path: std::path::PathBuf, block: u64) -> Self {
        let reserved = Arc::new(Reserved::new(path, block));
        let floor = match reserved.read() {
            Ok(floor) => floor,
            Err(why) => {
                // The floor is unknown: the file is kept, nothing is reserved over it, and the
                // numbers of this run go unreserved, from the time.
                use std::sync::atomic::Ordering;
                reserved.unknown.store(true, Ordering::Release);
                reserved.lapsed.store(true, Ordering::Release);
                reserved.refused.store(true, Ordering::Relaxed);
                eprintln!(
                    "clarp-host: the reservation of event numbers at {} cannot be read ({why}): it is \
                     kept as it is, and this run numbers its events unreserved: a client that \
                     resumes across its next restart may be told it missed nothing",
                    reserved.path.display()
                );
                self.reserved = Some(reserved);
                return self;
            }
        };
        let recent = self
            .recent
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if floor > recent.first_id && recent.events.is_empty() {
            recent.first_id = floor;
            recent.next_id = floor;
        }
        recent.reservation_pending = true;
        self.reserved = Some(reserved);
        self.event_numbers_ready.send_replace(false);
        self
    }

    #[cfg(test)]
    fn reserving_in_blocks(self, path: std::path::PathBuf, block: u64) -> Self {
        let hub = self.preparing_in_blocks(path, block);
        hub.finish_reservation();
        hub
    }

    /// Whether a new stream is still waiting for its initial numbered history.
    pub(crate) fn event_numbers_pending(&self) -> bool {
        !*self.event_numbers_ready.borrow()
    }

    /// Resolves at the end of the initial reservation attempt.
    pub fn event_numbers_ready(
        &self,
    ) -> impl std::future::Future<Output = ()> + Send + 'static + use<> {
        let mut ready = self.event_numbers_ready.subscribe();
        async move {
            let _ = ready.wait_for(|ready| *ready).await;
        }
    }

    /// Writes the initial reservation off the HTTP and agent threads. If the
    /// disk refuses it, keep the same explicit unreserved fallback as before.
    pub fn reserve_at_start(self: &Arc<Self>) {
        if !self.event_numbers_pending() {
            return;
        }
        let hub = self.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("event-reserve-first".into())
            .spawn(move || hub.finish_reservation())
        {
            if let Some(reserved) = &self.reserved {
                reserved.refused(&error);
            }
            let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
            self.send_initial_history(&mut recent);
        }
    }

    fn finish_reservation(&self) {
        let Some(reserved) = &self.reserved else {
            return;
        };
        if !self.event_numbers_pending() {
            return;
        }
        let mut end = self
            .recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .first_id
            .saturating_add(reserved.block);
        loop {
            // Never hold recent history while waiting for the filesystem.
            let result = reserved.reserve(end);
            let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
            if let Err(error) = result {
                reserved.refused(&error);
                self.send_initial_history(&mut recent);
                return;
            }
            if recent.next_id <= end {
                self.send_initial_history(&mut recent);
                return;
            }
            end = recent.next_id.saturating_add(reserved.block);
        }
    }

    /// The lock excludes a publisher between these events and the next live one.
    fn send_initial_history(&self, recent: &mut Recent) {
        for published in &recent.events {
            let _ = self.live.send(published.clone());
        }
        recent.reservation_pending = false;
        self.event_numbers_ready.send_replace(true);
    }

    /// When this run of the Host started.
    pub fn started_ms(&self) -> i64 {
        self.started_ms
    }

    /// An agent's status or queue moved: its availability is looked at again. Does not wait.
    pub(crate) fn availability_moved(&self, agent_id: &str) {
        let mut moved = self
            .availability_moved
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if moved.insert(agent_id.to_owned()) && moved.len() == 1 {
            self.availability_woken.notify_one();
        }
    }

    /// The agents whose status or queue moved since this was last asked.
    pub(crate) fn take_availability_moved(&self) -> HashSet<String> {
        std::mem::take(
            &mut *self
                .availability_moved
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Resolves when an agent's status or queue moved ([`Hub::availability_moved`]).
    pub(crate) async fn availability_wait(&self) {
        self.availability_woken.notified().await;
    }

    /// The Host is stopping, with what every event stream is sent before it ends.
    pub fn close_streams_with(&self, farewell: &Value) {
        *self.farewell.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(Arc::from(farewell.to_string()));
        self.close_streams();
    }

    /// What an event stream is sent as its last frame, when the Host said one.
    pub(crate) fn farewell(&self) -> Option<Arc<str>> {
        self.farewell
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The Host is stopping: every event stream open now, or opened after, ends (issue 880).
    pub fn close_streams(&self) {
        self.closing.send_replace(true);
    }

    /// Resolves once the Host is stopping ([`Hub::close_streams`]), at once when it already
    /// is. What an event stream waits on beside its events.
    pub fn closing(&self) -> impl std::future::Future<Output = ()> + Send + 'static + use<> {
        let mut closing = self.closing.subscribe();
        async move {
            // A sender that is gone is a Host that is gone: the stream ends then too.
            let _ = closing.wait_for(|closing| *closing).await;
        }
    }

    /// Monotonic counter bumped on every published event or ended turn.
    #[allow(dead_code)]
    pub(crate) fn activity_seq(&self) -> u64 {
        self.activity_seq.load(Ordering::Acquire)
    }

    /// Latest event or turn-end timestamp recorded on this Hub (0 if none yet).
    #[allow(dead_code)]
    pub(crate) fn last_activity_ms(&self) -> i64 {
        self.last_activity_ms.load(Ordering::Acquire)
    }

    /// An agent's turn ended: kept for the experience watcher. Does not wait.
    pub(crate) fn turn_ended(&self, ended: crate::experience_watch::Ended) {
        self.last_activity_ms.fetch_max(ended.at, Ordering::Release);
        self.activity_seq.fetch_add(1, Ordering::Release);
        let mut ends = self
            .turn_ends
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if ends.len() >= TURN_ENDS_MAX {
            ends.pop_front();
        }
        ends.push_back(ended);
    }

    /// The turns that ended since they were last taken.
    pub(crate) fn take_turn_ends(&self) -> Vec<crate::experience_watch::Ended> {
        let mut ends = self
            .turn_ends
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *ends).into()
    }

    pub(crate) fn queue_roster(
        &self,
        roster: &Arc<watch::Receiver<Arc<Directory>>>,
    ) -> Result<(), &'static str> {
        self.queue_roster
            .set(Arc::downgrade(roster))
            .map_err(|_| "the queue roster is already attached")
    }

    pub(crate) fn queue_directory(&self) -> Option<Arc<Directory>> {
        let roster = self.queue_roster.get()?.upgrade()?;
        let directory = roster.borrow().clone();
        Some(directory)
    }

    /// An agent says how many of its requests wait for the user. Answers how many wait in
    /// all: the count the apps are told.
    pub fn waiting_for_user(&self, agent_id: &str, count: usize) -> usize {
        let mut waiting = self.waiting.lock().unwrap_or_else(PoisonError::into_inner);
        let before = waiting.get(agent_id).copied().unwrap_or(0);
        if count == 0 {
            waiting.remove(agent_id);
        } else {
            waiting.insert(agent_id.to_string(), count);
        }
        if before != count {
            self.badge.send_modify(|changes| *changes += 1);
        }
        waiting.values().sum()
    }

    /// What waits for the user changed apart from the agents' requests: what reached the owner
    /// of a janitor that fails.
    pub fn badge_moved(&self) {
        self.badge.send_modify(|changes| *changes += 1);
    }

    /// Wakes whenever what waits for the user changed.
    pub fn badge(&self) -> tokio::sync::watch::Receiver<u64> {
        self.badge.subscribe()
    }

    /// Follows what every agent's turn shows: each time a status changes, an event with
    /// that status alone, as the stream of turns would have told it.
    pub fn statuses(&self) -> broadcast::Receiver<Arc<Value>> {
        self.statuses.subscribe()
    }

    /// Numbers an event, keeps it for those who reconnect and sends it to those who listen.
    /// The event is the object a client will read; its number is added to it here.
    pub fn publish(&self, event: Value, now_ms: i64) -> u64 {
        self.last_activity_ms.fetch_max(now_ms, Ordering::Release);
        self.activity_seq.fetch_add(1, Ordering::Release);
        // A helper that starts or stops can move the rows of the helpers above it, which are
        // shown at work while it works (issue 936): each is told after it, as its own event.
        let directory = (event["type"] == "agent-roster")
            .then(|| self.queue_directory())
            .flatten();
        let roster = directory.as_deref().map(crate::roster_fields::Roster::new);
        let makers = roster
            .as_ref()
            .map(|roster| crate::roster_fields::makers_moved(&event, roster))
            .unwrap_or_default();
        let id = self.numbered(event, now_ms, roster.as_ref());
        for session in makers {
            let told = crate::wire::roster("helper-state", &session);
            self.numbered(told, now_ms, roster.as_ref());
        }
        id
    }

    fn numbered(
        &self,
        mut event: Value,
        now_ms: i64,
        roster: Option<&crate::roster_fields::Roster<'_>>,
    ) -> u64 {
        if let Some(profiles) = self.profiles.get() {
            profiles.add_to(&mut event);
        }
        // What an event about one agent's row changed, as the row has it now (issue 809).
        if event["type"] == "agent-roster"
            && let Some(roster) = roster
        {
            crate::roster_fields::add_to(&mut event, roster);
        }
        let (preview, is_ring, has_rows_from, module) = extract_meta(&event);
        let is_object = if let Some(fields) = event.as_object_mut() {
            fields.remove("event_id");
            true
        } else {
            false
        };
        // Serialize the event body outside the hub lock; only the numeric `event_id` field is
        // spliced in once the sequence number is allocated under the lock.
        let mut json = event.to_string();
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let id = recent.next_id;
        let pending = recent.reservation_pending;
        if !pending && let Some(reserved) = &self.reserved {
            reserved.cover(id);
        }
        recent.next_id += 1;
        if is_object && json.ends_with('}') {
            use std::fmt::Write as _;
            json.pop();
            if json.len() > 1 {
                json.push(',');
            }
            let _ = write!(json, "\"event_id\":{id}}}");
        }
        let id_str = format_id_str(id);
        let sse_frame = format_sse_frame(&json, &id_str);
        let published = Arc::new(Published {
            id,
            id_str,
            at_ms: now_ms,
            json: Arc::from(json),
            sse_frame,
            preview,
            is_ring,
            has_rows_from,
            module,
        });
        while recent.events.len() >= KEEP_MAX
            || recent
                .events
                .front()
                .is_some_and(|old| now_ms - old.at_ms > KEEP_MS)
        {
            recent.events.pop_front();
        }
        recent.events.push_back(published.clone());
        // Sent while the lock is held, so that what a new listener is given from the kept
        // events and what it then hears live join up without a gap or a repeat.
        if !pending {
            let _ = self.live.send(published);
        }
        id
    }

    /// A live notification without a cursor or a replay record.
    pub fn ephemeral(&self, event: Value, at_ms: i64) {
        let _ = self
            .live
            .send(Arc::new(Published::from_value(0, at_ms, &event)));
    }

    /// The name of this run of the Host: what a `live` event and `GET /live` say under `epoch`.
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// Sends a `live` event to the connections that asked to be shown agents' turns. The
    /// reading of the clock in it is this moment's: a client sets its own clock by it.
    pub fn show(
        &self,
        mut event: Value,
        now_ms: i64,
        working: Option<(&str, &crate::wire::WorkingWith)>,
    ) {
        if self.statuses.receiver_count() > 0 {
            let ops = event["ops"].as_array().into_iter().flatten();
            let mut statuses = ops.filter(|op| op["op"] == "status");
            if let Some(status) = statuses.next_back() {
                let mut told = json!({
                    "type": "live", "agent_id": event["agent_id"], "session": event["session"],
                    "ops": [status],
                });
                if let Some((trace, who)) = working
                    && status["activity"]["turn_id"] == trace
                {
                    who.tell(&mut told);
                }
                let _ = self.statuses.send(Arc::new(told));
            }
        }
        if self.shown.receiver_count() == 0 {
            return;
        }
        event["server_now_ms"] = json!(now_ms);
        let whole = event.to_string();
        let whole_frame = format_sse_frame(&whole, "");
        let (total_ops, status_or_turn_count, turn_count) =
            event["ops"]
                .as_array()
                .map_or((0usize, 0usize, 0usize), |ops| {
                    let mut st = 0usize;
                    let mut t = 0usize;
                    for op in ops {
                        match op["op"].as_str() {
                            Some("turn") => {
                                st += 1;
                                t += 1;
                            }
                            Some("status") => st += 1,
                            _ => {}
                        }
                    }
                    (ops.len(), st, t)
                });
        let session = event["session"].as_str().unwrap_or("").to_string();
        let agent_id = event["agent_id"].as_str().unwrap_or("").to_string();
        let (summary_frame, turns_frame) = if status_or_turn_count == 0 {
            // Fast path for streaming text/tool deltas: zero extra allocations or serializations.
            (None, None)
        } else {
            let summary_frame = if status_or_turn_count == total_ops {
                Some(whole_frame.clone())
            } else {
                let of_all: Vec<Value> = event["ops"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|op| matches!(op["op"].as_str(), Some("status" | "turn")))
                    .cloned()
                    .collect();
                event["ops"] = Value::Array(of_all);
                Some(format_sse_value_frame(&event))
            };
            let turns_frame = if turn_count == 0 {
                None
            } else if turn_count == status_or_turn_count {
                summary_frame.clone()
            } else {
                let turn_ops: Vec<Value> = event["ops"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|op| op["op"] == "turn")
                    .cloned()
                    .collect();
                event["ops"] = Value::Array(turn_ops);
                Some(format_sse_value_frame(&event))
            };
            (summary_frame, turns_frame)
        };
        let _ = self.shown.send(Arc::new(Shown {
            session,
            agent_id,
            whole,
            whole_frame,
            summary_frame,
            turns_frame,
        }));
    }

    /// Starts watching what agents' turns show. Nothing from before is given.
    pub fn watch(&self) -> broadcast::Receiver<Arc<Shown>> {
        self.shown.subscribe()
    }

    /// Starts listening. Returns the kept events after `after` (all of them when the client
    /// names none), and the receiver for everything from here on.
    pub fn subscribe(
        &self,
        after: Option<u64>,
    ) -> (Vec<Arc<Published>>, broadcast::Receiver<Arc<Published>>) {
        let recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let missed = recent
            .events
            .iter()
            .filter(|event| after.is_none_or(|after| event.id > after))
            .cloned()
            .collect();
        (missed, self.live.subscribe())
    }

    /// Takes up the events after `after` (`None`: nothing is missed; the connection stands at
    /// the newest), judged under the same lock that takes them.
    pub fn resume(&self, after: Option<u64>) -> Resumed {
        let recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let head = recent.next_id.saturating_sub(1);
        let Some(after) = after else {
            return Resumed {
                missed: Vec::new(),
                live: self.live.subscribe(),
                truncated: false,
                head,
            };
        };
        let missed: Vec<Arc<Published>> = recent
            .events
            .iter()
            .filter(|event| event.id > after)
            .cloned()
            .collect();
        let oldest = recent
            .events
            .front()
            .map_or(recent.next_id, |event| event.id);
        // A number this run never gave out (an earlier run's, or one it has not reached), or
        // one older than what is kept: what came after it is not all here.
        let truncated = after < recent.first_id || after >= recent.next_id || oldest > after + 1;
        Resumed {
            missed,
            live: self.live.subscribe(),
            truncated,
            head,
        }
    }
}

/// How many event numbers a run reserves on disk at a time.
const BLOCK: u64 = 1 << 20;

/// The numbers this Host's events may have, reserved on disk before any of them is given out
/// (issue 935). The file says the end of the last reservation; a run starts at or above it, and
/// gives out no number at or above its own reservation's end before that end is on disk. So no
/// run gives out a number an earlier run may have given out, whether that run stopped, failed to
/// write at its stop, or crashed: a client resuming from an earlier run's number is always told
/// that it missed something. The next block is reserved in the background when half of this one is
/// used; a publish waits for the disk only where a block runs out before that is done.
///
/// Where the disk refuses a reservation, the guarantee lapses, and that is said once: numbers go
/// on being given out above the last reservation on disk, unreserved, so that the apps go on
/// hearing of changes, and a later run that follows a crash may give out some of them again. No
/// publish then touches the disk: the reservation is tried again in the background, at most every
/// 30 seconds, and the guarantee holds again once one is on disk above the numbers given out.
pub struct Reserved {
    path: std::path::PathBuf,
    block: u64,
    /// The end of what is on disk: no number at or above it has been given out.
    end: std::sync::atomic::AtomicU64,
    /// One write at a time.
    writing: Mutex<()>,
    /// A reservation ahead is being written.
    ahead: std::sync::atomic::AtomicBool,
    /// The disk refused a reservation: said once.
    refused: std::sync::atomic::AtomicBool,
    /// The last reservation was refused: numbers are being given out unreserved.
    lapsed: std::sync::atomic::AtomicBool,
    /// When the reservation was last tried again while lapsed.
    tried: Mutex<Option<std::time::Instant>>,
    /// How many times a reservation was written or tried: what a test of the lapse counts.
    attempts: std::sync::atomic::AtomicU64,
    /// The file is there and cannot be read: the floor is unknown, and the file is kept as it
    /// is: nothing is written over it, for the end it holds may be above anything this run knows.
    unknown: std::sync::atomic::AtomicBool,
}

/// How often a lapsed reservation is tried again, in the background.
const RETRY_LAPSED: std::time::Duration = std::time::Duration::from_secs(30);

impl Reserved {
    fn new(path: std::path::PathBuf, block: u64) -> Self {
        Self {
            path,
            block,
            end: std::sync::atomic::AtomicU64::new(0),
            writing: Mutex::new(()),
            ahead: std::sync::atomic::AtomicBool::new(false),
            refused: std::sync::atomic::AtomicBool::new(false),
            lapsed: std::sync::atomic::AtomicBool::new(false),
            tried: Mutex::new(None),
            attempts: std::sync::atomic::AtomicU64::new(0),
            unknown: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The end of the last reservation any run made: 0 where no file is there, and an error where
    /// one is and cannot be read as a whole reservation (its digits and the newline after them, so
    /// that a file cut short is never taken for a lower end).
    fn read(&self) -> Result<u64, String> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(why) => return Err(why.to_string()),
        };
        text.strip_suffix('\n')
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse().ok())
            .ok_or_else(|| "it holds no whole reservation".to_string())
    }

    /// Makes `end` the reservation on disk, if it is not already: written beside, flushed,
    /// renamed over, and the folder flushed, so that a crash leaves the old end or the new one.
    fn reserve(&self, end: u64) -> std::io::Result<()> {
        use std::io::Write as _;
        use std::sync::atomic::Ordering;
        let _one = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        if self.end.load(Ordering::Acquire) >= end {
            return Ok(());
        }
        if self.unknown.load(Ordering::Acquire) {
            return Err(std::io::Error::other(
                "the reservation on disk could not be read, and is kept as it is",
            ));
        }
        self.attempts.fetch_add(1, Ordering::Relaxed);
        let beside = self.path.with_extension("new");
        let mut file = std::fs::File::create(&beside)?;
        file.write_all(format!("{end}\n").as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&beside, &self.path)?;
        if let Some(folder) = self.path.parent() {
            std::fs::File::open(folder)?.sync_all()?;
        }
        self.end.store(end, Ordering::Release);
        Ok(())
    }

    fn refused(&self, why: &std::io::Error) {
        self.lapsed
            .store(true, std::sync::atomic::Ordering::Release);
        if !self
            .refused
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            eprintln!(
                "clarp-host: the numbers of its events could not be reserved on disk ({why}): a \
                 client that resumes across a crash of this run may be told it missed nothing"
            );
        }
    }

    /// The number `id` is about to be given out: it is covered by what is on disk, and the next
    /// block is on its way once half of this one is used. Lapsed, it touches no disk.
    fn cover(self: &Arc<Self>, id: u64) {
        use std::sync::atomic::Ordering;
        let end = self.end.load(Ordering::Acquire);
        if id >= end {
            if self.lapsed.load(Ordering::Acquire) {
                self.retry(id);
                return;
            }
            // Run out before the reservation ahead was on disk: this number waits for it.
            if let Err(why) = self.reserve(id.saturating_add(self.block)) {
                self.refused(&why);
            }
            return;
        }
        if id.saturating_add(self.block / 2) >= end {
            self.ahead(end.saturating_add(self.block));
        }
    }

    /// Lapsed: the reservation is tried again in the background, at most every `RETRY_LAPSED`.
    fn retry(self: &Arc<Self>, id: u64) {
        let mut tried = self.tried.lock().unwrap_or_else(PoisonError::into_inner);
        if tried.is_some_and(|at| at.elapsed() < RETRY_LAPSED) {
            return;
        }
        *tried = Some(std::time::Instant::now());
        drop(tried);
        // The block ahead of the number given out now: numbers given out meanwhile are within it.
        self.ahead(id.saturating_add(self.block));
    }

    /// Writes the reservation up to `end` on a thread of its own, one at a time.
    fn ahead(self: &Arc<Self>, end: u64) {
        use std::sync::atomic::Ordering;
        if self.ahead.swap(true, Ordering::AcqRel) {
            return;
        }
        let reserved = self.clone();
        let spawned = std::thread::Builder::new()
            .name("event-reserve".into())
            .spawn(move || {
                match reserved.reserve(end) {
                    Ok(()) => reserved.lapsed.store(false, Ordering::Release),
                    Err(why) => reserved.refused(&why),
                }
                reserved.ahead.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            self.ahead.store(false, Ordering::Release);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn roster(kind: &str) -> Value {
        json!({ "type": "agent-roster", "kind": kind })
    }

    #[tokio::test]
    async fn startup_numbers_are_kept_off_the_wire_until_the_reservation_is_written() {
        let place =
            std::env::temp_dir().join(format!("clarp-deferred-events-{}", crate::ids::hex(8)));
        std::fs::create_dir(&place).unwrap();
        let file = place.join("event-numbers");
        let floor = (1_700_000_000_u64 << 20) + 16;
        std::fs::write(&file, format!("{floor}\n")).unwrap();
        let now = 1_700_000_000_000;
        let hub = Arc::new(Hub::new(now).preparing_in_blocks(file.clone(), 8));
        let mut heard = hub.live.subscribe();
        let first = hub.publish(roster("first"), now);
        let second = hub.publish(roster("second"), now + 1);
        assert_eq!((first, second), (floor, floor + 1));
        assert!(hub.event_numbers_pending());
        assert!(matches!(
            heard.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            format!("{floor}\n")
        );

        hub.reserve_at_start();
        tokio::time::timeout(std::time::Duration::from_secs(5), hub.event_numbers_ready())
            .await
            .unwrap();
        let end: u64 = std::fs::read_to_string(&file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(end > second);
        assert_eq!(heard.try_recv().unwrap().id, first);
        assert_eq!(heard.try_recv().unwrap().id, second);
        assert!(matches!(
            heard.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        let mut resumed = hub.resume(Some(floor - 1));
        assert!(resumed.truncated);
        assert_eq!(
            resumed
                .missed
                .iter()
                .map(|event| event.id)
                .collect::<Vec<_>>(),
            [first, second]
        );
        let next = hub.publish(roster("next"), now + 2);
        assert_eq!(resumed.live.try_recv().unwrap().id, next);
        std::fs::remove_dir_all(place).unwrap();
    }

    #[test]
    fn events_are_numbered_kept_and_heard_without_a_gap() {
        let hub = Hub::new(1_700_000_000_000);
        let first = hub.publish(roster("one"), 1_700_000_000_000);
        let second = hub.publish(roster("two"), 1_700_000_000_001);
        assert_eq!(second, first + 1);

        let (missed, mut live) = hub.subscribe(Some(first));
        assert_eq!(
            missed.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![second]
        );
        let third = hub.publish(roster("three"), 1_700_000_000_002);
        let heard = live.try_recv().unwrap();
        assert_eq!(heard.id, third);
        assert!(heard.json.contains("\"type\":\"agent-roster\"") && heard.json.contains("three"));
        assert!(heard.json.contains(&format!("\"event_id\":{third}")));

        let (everything, _) = hub.subscribe(None);
        assert_eq!(
            everything.len(),
            3,
            "a client that names no event is given what is kept"
        );
    }

    #[test]
    fn no_run_gives_out_a_number_an_earlier_run_may_have_given_out_however_that_run_ended() {
        let place = std::env::temp_dir().join(format!("hub-reserved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&place);
        std::fs::create_dir_all(&place).unwrap();
        let file = place.join("event-numbers");
        let now = 1_700_000_000_000;
        let run = |at: i64| Hub::new(at).reserving_in_blocks(file.clone(), 8);

        // Without a reservation two runs in one second of numbers give out the same numbers, and a
        // client resuming from the old run's last is told nothing was missed.
        let old = Hub::new(now);
        let b = old.publish(roster("one"), now);
        let last = old.publish(roster("two"), now + 1);
        let unreserved = Hub::new(now + 500);
        let reused: Vec<u64> = (0..3)
            .map(|n| unreserved.publish(roster("new"), now + 500 + n))
            .collect();
        assert_eq!(reused, vec![b, b + 1, b + 2]);
        assert!(!unreserved.resume(Some(last)).truncated);

        // A runs past two blocks (one reserved ahead while it ran), then crashes: nothing is written
        // at its end. B starts in the same second, gives out numbers, and crashes too. C as well.
        let a = run(now);
        let a_ids: Vec<u64> = (0..20).map(|n| a.publish(roster("a"), now + n)).collect();
        drop(a);
        let b_run = run(now + 300);
        let b_ids: Vec<u64> = (0..5)
            .map(|n| b_run.publish(roster("b"), now + 300 + n))
            .collect();
        assert!(
            b_ids[0] > *a_ids.last().unwrap(),
            "{b_ids:?} after {a_ids:?}"
        );
        drop(b_run);
        let c = run(now + 600);
        let c_first = c.publish(roster("c"), now + 600);
        assert!(
            c_first > *b_ids.last().unwrap(),
            "{c_first} after {b_ids:?}"
        );
        // A client resuming from B's last number is told it missed something, and given C's.
        let resumed = c.resume(Some(*b_ids.last().unwrap()));
        assert!(resumed.truncated);
        assert_eq!(resumed.missed.len(), 1);

        // Every number given out was below the reservation on disk when it was given out.
        let on_disk: u64 = std::fs::read_to_string(&file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(on_disk > c_first);
        // A reservation file that is there and cannot be read is kept as it is: never written over
        // with a lower end, the run lapsed from its start, its numbers unreserved.
        for (name, kept) in [("malformed", "18829279\nnot a number\n"), ("cut", "18829")] {
            let path = place.join(name);
            std::fs::write(&path, kept).unwrap();
            let unknown = Hub::new(now).reserving_in_blocks(path.clone(), 8);
            for n in 0..20 {
                unknown.publish(roster("unknown"), now + n);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert_eq!(std::fs::read_to_string(&path).unwrap(), kept, "{name}");
            let reserved = unknown.reserved.as_ref().unwrap();
            assert!(
                reserved.lapsed.load(std::sync::atomic::Ordering::Acquire),
                "{name}"
            );
            assert_eq!(
                reserved.attempts.load(std::sync::atomic::Ordering::Relaxed),
                0,
                "{name}"
            );
        }
        let folder = place.join("a-folder");
        std::fs::create_dir_all(&folder).unwrap();
        let unreadable = Hub::new(now).reserving_in_blocks(folder.clone(), 8);
        unreadable.publish(roster("unknown"), now);
        assert!(folder.is_dir());
        assert!(
            unreadable
                .reserved
                .as_ref()
                .unwrap()
                .unknown
                .load(std::sync::atomic::Ordering::Acquire)
        );
        // A reservation that cannot be written lapses: the hub goes on giving out numbers, and no
        // publish touches the disk; it is tried again in the background, at most every 30 s.
        let unwritable = Hub::new(now).reserving_in_blocks(place.join("no/such/folder/file"), 8);
        let given: Vec<u64> = (0..100)
            .map(|n| unwritable.publish(roster("still"), now + n))
            .collect();
        assert!(given.windows(2).all(|pair| pair[1] == pair[0] + 1));
        std::thread::sleep(std::time::Duration::from_millis(200));
        let reserved = unwritable.reserved.as_ref().unwrap();
        let tried = reserved.attempts.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            tried <= 2,
            "the disk was tried {tried} times for 100 events"
        );
        assert!(reserved.lapsed.load(std::sync::atomic::Ordering::Acquire));
        std::fs::remove_dir_all(&place).unwrap();
    }

    #[test]
    fn what_a_turn_shows_goes_whole_to_those_who_follow_it_and_in_short_to_the_rest() {
        let hub = Hub::new(1_700_000_000_000);
        assert_eq!(hub.epoch(), "018bcfe56800");
        let event = |ops: Value| json!({"type": "live", "agent_id": "a1", "session": "claire", "lseq": 4, "server_now_ms": 1, "ops": ops});
        // Nobody watches: nothing is made.
        hub.show(event(json!([{"op": "status"}])), 5, None);
        let mut watching = hub.watch();
        hub.show(
            event(json!([{"op": "upsert", "id": "cl:1"}, {"op": "status", "activity": {}}, {"op": "turn"}])),
            7,
            None,
        );
        hub.show(event(json!([{"op": "append", "id": "cl:1"}])), 8, None);
        let first = watching.try_recv().unwrap();
        let wanted = |names: &[&str]| names.iter().map(|name| (*name).to_string()).collect();
        let whole: Value =
            serde_json::from_str(first.for_one(&wanted(&["claire"])).unwrap()).unwrap();
        assert_eq!(whole["ops"].as_array().unwrap().len(), 3);
        assert_eq!(
            whole["server_now_ms"], 7,
            "the clock is read when it is sent"
        );
        assert_eq!(
            first.for_one(&wanted(&["a1"])),
            first.for_one(&wanted(&["*"]))
        );
        let short: Value =
            serde_json::from_str(first.for_one(&wanted(&["mike"])).unwrap()).unwrap();
        let ops: Vec<&str> = short["ops"]
            .as_array()
            .unwrap()
            .iter()
            .map(|op| op["op"].as_str().unwrap())
            .collect();
        assert_eq!(ops, ["status", "turn"]);
        assert_eq!(short["lseq"], 4, "under the same number");
        // A stream that shows previews: whole where it shows the chat whole, else its turn ops.
        assert_eq!(first.for_previews(true), Some(first.whole.as_str()));
        let turns: Value = serde_json::from_str(first.for_previews(false).unwrap()).unwrap();
        assert_eq!(turns["ops"], json!([{"op": "turn"}]));
        assert_eq!(turns["lseq"], 4);
        assert_eq!(
            first.for_one(&wanted(&[])),
            first.for_one(&wanted(&["mike"]))
        );
        // An event with nothing for a list of agents is for those who follow the agent alone.
        let second = watching.try_recv().unwrap();
        assert!(second.for_one(&wanted(&["claire"])).is_some());
        assert_eq!(second.for_one(&wanted(&["mike"])), None);
        assert_eq!(second.for_previews(false), None);
        assert!(watching.try_recv().is_err());
    }

    #[test]
    fn a_resume_says_whether_the_kept_events_reach_back_to_it() {
        let hub = Hub::new(1_700_000_000_000);
        let first = hub.publish(roster("one"), 1_700_000_000_000);
        let second = hub.publish(roster("two"), 1_700_000_000_001);
        let whole = hub.resume(Some(first));
        assert_eq!(
            whole.missed.iter().map(|e| e.id).collect::<Vec<_>>(),
            vec![second]
        );
        assert!(!whole.truncated);
        assert_eq!(whole.head, second);
        assert!(!hub.resume(Some(second)).truncated, "nothing missed");
        assert!(hub.resume(Some(second)).missed.is_empty());
        // No cursor: nothing is missed, and the connection stands at the newest.
        let fresh = hub.resume(None);
        assert!(fresh.missed.is_empty() && !fresh.truncated);
        assert_eq!(fresh.head, second);
        // A number of an earlier run, or one this run never gave.
        assert!(hub.resume(Some(first - 1)).truncated);
        assert!(hub.resume(Some(second + 1)).truncated);
        // Forgotten: the run went on past what it keeps.
        hub.publish(roster("much later"), 1_700_000_000_000 + KEEP_MS + 5);
        let cut = hub.resume(Some(first));
        assert_eq!((cut.missed.len(), cut.truncated), (1, true));
        // What is heard after a resume follows what it was given, with no gap.
        let mut taken = hub.resume(Some(cut.head));
        let next = hub.publish(roster("after"), 1_700_000_000_000 + KEEP_MS + 6);
        assert_eq!(taken.live.try_recv().unwrap().id, next);
    }

    #[test]
    fn old_events_are_forgotten_and_a_later_hub_starts_above_an_earlier_one() {
        let hub = Hub::new(1_700_000_000_000);
        let old = hub.publish(roster("old"), 1_700_000_000_000);
        let new = hub.publish(roster("new"), 1_700_000_000_000 + KEEP_MS + 1);
        let (kept, _) = hub.subscribe(None);
        assert_eq!(kept.iter().map(|e| e.id).collect::<Vec<_>>(), vec![new]);
        assert!(new > old);

        let later = Hub::new(1_700_000_001_000);
        assert!(
            later.publish(roster("after a restart"), 1_700_000_001_000) > new,
            "a hub started a second later numbers above the one before it"
        );
    }

    #[test]
    fn sse_frame_formatting_handles_single_and_multiline_payloads() {
        assert_eq!(
            &format_sse_frame("{\"ok\":true}", "")[..],
            b"data: {\"ok\":true}\n\n"
        );
        assert_eq!(
            &format_sse_frame("{\"ok\":true}", "42")[..],
            b"data: {\"ok\":true}\nid: 42\n\n"
        );
        assert_eq!(
            &format_sse_frame("a\nb\r\nc", "7")[..],
            b"data: a\ndata: b\ndata: c\nid: 7\n\n"
        );
    }

    #[test]
    fn event_module_classifies_optional_modules_and_preserves_core_events() {
        // Optional modules are tagged cleanly.
        assert_eq!(
            event_module(&json!({"type": "agent-ring", "ring_id": "r1"})),
            Some(Module::Calls)
        );
        assert_eq!(
            event_module(&json!({"type": "group-call", "call_id": "c1"})),
            Some(Module::Calls)
        );
        assert_eq!(
            event_module(&json!({"type": "audio", "name": "clip.mp3"})),
            Some(Module::Voice)
        );
        assert_eq!(
            event_module(&json!({"type": "tts-error", "session": "s1"})),
            Some(Module::Voice)
        );
        assert_eq!(
            event_module(
                &json!({"type": "agent-roster", "kind": "voice-changed", "session": "s1"})
            ),
            Some(Module::Voice)
        );
        assert_eq!(
            event_module(&json!({"type": "agent-roster", "kind": "voice-profile"})),
            Some(Module::Voice)
        );
        assert_eq!(
            event_module(&json!({"type": "agent-roster", "kind": "janitor-changed"})),
            Some(Module::Janitors)
        );
        assert_eq!(
            event_module(&json!({"type": "agent-roster", "kind": "janitor-attention"})),
            Some(Module::Janitors)
        );
        assert_eq!(
            event_module(&json!({"type": "team-updated", "team_id": "t1"})),
            Some(Module::Teams)
        );
        assert_eq!(
            event_module(&json!({"type": "story-published", "id": "st1"})),
            Some(Module::Stories)
        );
        assert_eq!(
            event_module(&json!({"type": "artifact-updated", "artifact_type": "story"})),
            Some(Module::Stories)
        );
        assert_eq!(
            event_module(&json!({"type": "dashboard-updated", "id": "d1"})),
            Some(Module::Dashboards)
        );
        assert_eq!(
            event_module(&json!({"type": "intention-updated", "id": "i1"})),
            Some(Module::Intentions)
        );
        assert_eq!(
            event_module(&json!({"type": "goal-updated", "plan_id": "p1"})),
            Some(Module::Goals)
        );
        assert_eq!(
            event_module(&json!({"type": "task-plan-updated", "plan_id": "p1"})),
            Some(Module::Goals)
        );
        assert_eq!(
            event_module(&json!({"type": "oracle_v2.session", "state": "open"})),
            Some(Module::Oracle)
        );
        assert_eq!(
            event_module(&json!({"type": "orchestrator-decision", "session": "s1"})),
            Some(Module::Oracle)
        );

        // Core events (agent, message, turn, artifact, decision, update) always stay untagged.
        for core_event in [
            json!({"type": "transcript-updated", "session": "s1"}),
            json!({"type": "agent-state", "session": "s1", "kind": "thinking"}),
            json!({"type": "agent-activity", "session": "s1"}),
            json!({"type": "agent-roster"}),
            json!({"type": "agent-roster", "kind": "agent-created", "session": "s1"}),
            json!({"type": "agent-roster", "kind": "availability", "session": "s1"}),
            json!({"type": "agent-roster", "resync": true, "truncated": false, "skipped": 0}),
            json!({"type": "artifact-updated", "session": "s1", "artifact_id": "a1"}),
            json!({"type": "attention-updated", "attention_count": 2}),
            json!({"type": "queue-updated", "session": "s1"}),
            json!({"type": "server-version", "version": "1.0"}),
            json!({"type": "host-updating"}),
            json!({"type": "user-notification", "session": "s1"}),
        ] {
            assert_eq!(
                event_module(&core_event),
                None,
                "must stay core: {core_event}"
            );
        }
    }

    #[test]
    fn module_filter_combines_host_config_and_query_and_never_excludes_core() {
        let full = ModulesConfig::full();
        let default_filter = ModuleFilter::from_host_and_query(&full, None);
        assert!(default_filter.is_pass_through());
        for module in Module::ALL {
            assert!(default_filter.allows(Some(module)));
        }
        assert!(default_filter.allows(None));

        // Client query excludes optional modules and ignores unknown/core tokens.
        let query_filter = ModuleFilter::from_host_and_query(
            &full,
            Some("teams, stories, voice, chats, core, settings, unknown_mod"),
        );
        assert!(!query_filter.is_pass_through());
        assert!(!query_filter.allows(Some(Module::Teams)));
        assert!(!query_filter.allows(Some(Module::Stories)));
        assert!(!query_filter.allows(Some(Module::Voice)));
        assert!(query_filter.allows(Some(Module::Calls)));
        assert!(query_filter.allows(Some(Module::Janitors)));
        assert!(query_filter.allows(Some(Module::Chats)));
        assert!(query_filter.allows(Some(Module::Core)));
        assert!(query_filter.allows(Some(Module::Settings)));
        assert!(query_filter.allows(None));

        // Host standard profile disables optional modules automatically even with no query param.
        let standard = ModulesConfig::from_preset(crate::modules::Preset::Standard);
        let host_filter = ModuleFilter::from_host_and_query(&standard, None);
        assert!(!host_filter.allows(Some(Module::Teams)));
        assert!(!host_filter.allows(Some(Module::Janitors)));
        assert!(!host_filter.allows(Some(Module::Voice)));
        assert!(!host_filter.allows(Some(Module::Calls)));
        assert!(!host_filter.allows(Some(Module::Stories)));
        assert!(!host_filter.allows(Some(Module::Dashboards)));
        assert!(!host_filter.allows(Some(Module::Intentions)));
        assert!(host_filter.allows(None));
    }
}
