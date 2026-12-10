//! The hub: every change the Host tells its clients about is numbered here and fanned out.
//!
//! An event is a wake-up, not the data: it says that something changed, and the client asks what.
//! That is why the hub may forget. It keeps the last few minutes so that a client that drops for
//! a moment misses nothing; a client that was away for longer, or across a restart of the Host,
//! is told to look at everything again, and the conversations themselves tell it what is new.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use axum::body::Bytes;
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};

use crate::fleet::Directory;

mod reserved;
#[cfg(test)]
mod tests;

pub use reserved::Reserved;
use reserved::BLOCK;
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

/// Zero-copy UTF-8 string view backed by a shared [`Bytes`] allocation.
///
/// Slicing `json` directly out of a pre-framed SSE `Bytes` buffer lets a published or live
/// event keep both its JSON payload and its wire SSE frame in a single heap allocation.
#[derive(Clone, PartialEq, Eq)]
pub struct SharedStr(Bytes);

impl SharedStr {
    pub fn from_utf8_bytes(bytes: Bytes) -> Self {
        debug_assert!(std::str::from_utf8(&bytes).is_ok());
        Self(bytes)
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("")
    }

    #[cfg(test)]
    pub(crate) fn shares_allocation_with(&self, frame: &Bytes) -> bool {
        if self.0.is_empty() {
            return true;
        }
        let start = frame.as_ptr() as usize;
        let end = start + frame.len();
        let slice_start = self.0.as_ptr() as usize;
        let slice_end = slice_start + self.0.len();
        slice_start >= start && slice_end <= end
    }
}

impl std::ops::Deref for SharedStr {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<str> for SharedStr {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl std::fmt::Display for SharedStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::fmt::Debug for SharedStr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(self.as_str(), f)
    }
}

impl From<&str> for SharedStr {
    fn from(value: &str) -> Self {
        Self(Bytes::copy_from_slice(value.as_bytes()))
    }
}

impl From<String> for SharedStr {
    fn from(value: String) -> Self {
        Self(Bytes::from(value.into_bytes()))
    }
}

/// An event as it was sent: its number, its JSON (zero-copy slice of `sse_frame`), and its
/// pre-framed SSE wire bytes, written once for every connected subscriber.
#[derive(Debug)]
pub struct Published {
    pub id: u64,
    pub id_str: Arc<str>,
    pub at_ms: i64,
    pub json: SharedStr,
    pub sse_frame: Bytes,
    pub preview: Option<PreviewMeta>,
    pub is_ring: bool,
    /// Pre-extracted `ring_id` when `is_ring` is true, avoiding per-subscriber JSON re-parsing.
    pub ring_id: Option<Arc<str>>,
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
///
/// Every optional module is a Host feature in `features::CATALOG` and declares its own
/// [`crate::features::EventKinds`]; the hub delegates 100% of module event classification to
/// [`crate::features::event_module`].
pub fn event_module(event: &Value) -> Option<Module> {
    crate::features::event_module(event)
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

fn extract_meta(
    event: &Value,
) -> (
    Option<PreviewMeta>,
    bool,
    Option<Arc<str>>,
    bool,
    Option<Module>,
) {
    let kind = event["type"].as_str().unwrap_or("");
    let is_ring = kind == "agent-ring";
    let ring_id = is_ring
        .then(|| event["ring_id"].as_str().map(Arc::from))
        .flatten();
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
    (preview, is_ring, ring_id, has_rows_from, module)
}

/// Serializes `value` once directly into a single-allocation SSE frame (`data: <json>\n[id: ...\n]\n`)
/// and returns both a zero-copy [`SharedStr`] over the JSON payload and the framed [`Bytes`].
pub(crate) fn frame_value_with_id(value: &Value, id_str: &str) -> (SharedStr, Bytes) {
    let id_extra = if id_str.is_empty() {
        0
    } else {
        4 + id_str.len() + 1
    };
    let mut buf = Vec::with_capacity(256 + id_extra);
    buf.extend_from_slice(b"data: ");
    if serde_json::to_writer(&mut buf, value).is_err() {
        let frame = format_sse_frame("null", id_str);
        return (SharedStr::from("null"), frame);
    }
    let json_end = buf.len();
    if buf[6..json_end].iter().any(|&b| b == b'\n' || b == b'\r') {
        let raw_json = Bytes::copy_from_slice(&buf[6..json_end]);
        let shared = SharedStr::from_utf8_bytes(raw_json);
        let frame = format_sse_frame(shared.as_str(), id_str);
        return (shared, frame);
    }
    buf.push(b'\n');
    if !id_str.is_empty() {
        buf.extend_from_slice(b"id: ");
        buf.extend_from_slice(id_str.as_bytes());
        buf.push(b'\n');
    }
    buf.push(b'\n');
    let frame = Bytes::from(buf);
    let json = SharedStr::from_utf8_bytes(frame.slice(6..json_end));
    (json, frame)
}

impl Published {
    pub fn from_value(id: u64, at_ms: i64, event: &Value) -> Self {
        let (preview, is_ring, ring_id, has_rows_from, module) = extract_meta(event);
        let id_str = format_id_str(id);
        let (json, sse_frame) = frame_value_with_id(event, &id_str);
        Self {
            id,
            id_str,
            at_ms,
            json,
            sse_frame,
            preview,
            is_ring,
            ring_id,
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
pub(crate) fn format_sse_value_frame(value: &Value) -> Bytes {
    frame_value_with_id(value, "").1
}

/// What an agent's turn shows right now, as it is sent to those who asked to be shown
/// (`/events?live=`, `docs/live-items.md`). It has no number and is never kept: a client that
/// missed some asks for all of it (`GET /live`).
#[derive(Debug)]
pub struct Shown {
    pub session: String,
    pub agent_id: String,
    /// The event whole (zero-copy slice of `whole_frame`), for a connection that follows this
    /// agent (and `explain.rs`).
    pub whole: SharedStr,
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
    /// feature `agent_availability`), pre-framed once for all subscribers.
    farewell: Mutex<Option<Bytes>>,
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
            Some(format_sse_value_frame(farewell));
        self.close_streams();
    }

    /// What an event stream is sent as its last pre-framed SSE bytes, when the Host said one.
    pub(crate) fn farewell_frame(&self) -> Option<Bytes> {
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

    /// An agent's turn ended: kept for the experience watcher. Does not wait.
    pub(crate) fn turn_ended(&self, ended: crate::experience_watch::Ended) {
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
        let (preview, is_ring, ring_id, has_rows_from, module) = extract_meta(&event);
        let is_object = if let Some(fields) = event.as_object_mut() {
            fields.remove("event_id");
            true
        } else {
            false
        };
        // Serialize the event body once outside the hub lock directly into a single SSE buffer
        // (`data: <json>`). Under the lock we splice `"event_id":<id>}` in-place and append the
        // SSE trailer (`\nid: <id>\n\n`), then share one `Bytes` buffer between `sse_frame` and
        // `json` with zero extra allocations or memcpys.
        let mut buf = Vec::with_capacity(288);
        buf.extend_from_slice(b"data: ");
        if serde_json::to_writer(&mut buf, &event).is_err() {
            buf.extend_from_slice(b"null");
        }
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        let id = recent.next_id;
        let pending = recent.reservation_pending;
        if !pending && let Some(reserved) = &self.reserved {
            reserved.cover(id);
        }
        recent.next_id += 1;
        if is_object && buf.last() == Some(&b'}') {
            use std::io::Write as _;
            buf.pop();
            if buf.len() > 7 {
                buf.push(b',');
            }
            let _ = write!(buf, "\"event_id\":{id}}}");
        }
        let json_end = buf.len();
        let id_str = format_id_str(id);
        let (json, sse_frame) = if buf[6..json_end].iter().any(|&b| b == b'\n' || b == b'\r') {
            let shared = SharedStr::from_utf8_bytes(Bytes::copy_from_slice(&buf[6..json_end]));
            let frame = format_sse_frame(shared.as_str(), &id_str);
            (shared, frame)
        } else {
            buf.push(b'\n');
            if !id_str.is_empty() {
                buf.extend_from_slice(b"id: ");
                buf.extend_from_slice(id_str.as_bytes());
                buf.push(b'\n');
            }
            buf.push(b'\n');
            let frame = Bytes::from(buf);
            let shared = SharedStr::from_utf8_bytes(frame.slice(6..json_end));
            (shared, frame)
        };
        let published = Arc::new(Published {
            id,
            id_str,
            at_ms: now_ms,
            json,
            sse_frame,
            preview,
            is_ring,
            ring_id,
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
        let (whole, whole_frame) = frame_value_with_id(&event, "");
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

