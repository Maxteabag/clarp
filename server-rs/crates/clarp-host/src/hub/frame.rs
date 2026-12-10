//! Pre-framed SSE buffers (`SharedStr`), `Published`/`Shown` event frames, and module filtering.

use super::*;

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

pub(super) fn empty_id_str() -> Arc<str> {
    static EMPTY: OnceLock<Arc<str>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::from("")))
}

/// Formats a `u64` into a stack buffer with zero intermediate heap `String` allocation.
pub(super) fn format_u64_stack(mut id: u64, buf: &mut [u8; 20]) -> &str {
    let mut pos = buf.len();
    loop {
        pos -= 1;
        buf[pos] = b'0' + (id % 10) as u8;
        id /= 10;
        if id == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("")
}

pub(super) fn format_id_str(id: u64) -> Arc<str> {
    if id == 0 {
        empty_id_str()
    } else {
        let mut stack = [0u8; 20];
        Arc::from(format_u64_stack(id, &mut stack))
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

pub(super) fn extract_meta(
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


pub(super) fn frame_json(frame: &Bytes) -> &str {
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

