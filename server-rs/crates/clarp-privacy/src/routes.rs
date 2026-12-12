//! Route privacy classification table, path decoding, and target resolution.

use crate::redact::Withheld;

/// What a route answers, for the privacy guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// No agent's words.
    NoWords,
    /// Agents' words: refused when naming a withheld agent; otherwise JSON-redacted.
    Words(Names),
    /// SSE event stream: redacted frame by frame.
    Stream,
    /// Private operator status and non-JSON surfaces such as files or audio.
    /// If any agent is withheld, only a named readable agent can be served.
    OwnerOnly(Names),
}

/// How a route identifies the target agent(s) beyond query parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Names {
    /// Query parameters alone (`session`, `agent_id`).
    Query,
    /// Path segment at index `usize` (0-based after leading `/`).
    Segment(usize),
    /// Path segment at index `usize` is an artifact id.
    Artifact(usize),
    /// Query parameter `plan_id` identifies the owning agent.
    Plan,
    /// Path segment at index `usize` is a clip number.
    Clip(usize),
    /// Path segment at index `usize` is a gallery asset id.
    Media(usize),
    /// Route does not identify a single agent.
    Nobody,
}

use Class::{NoWords, OwnerOnly, Stream, Words};
use Names::{Artifact, Clip, Media, Nobody, Plan, Query, Segment};

/// Every `GET` route declared by the Host and its privacy class.
pub const CLASSES: &[(&str, Class)] = &[
    ("/", NoWords),
    ("/agent-conversations", Words(Query)),
    ("/agent-file", OwnerOnly(Query)),
    ("/agent-files", OwnerOnly(Query)),
    ("/agent-goal", Words(Query)),
    ("/agent-heartbeat/status", Words(Query)),
    ("/agent-helper-state", NoWords),
    ("/agent-model-options", NoWords),
    ("/agent-portrait-generation", NoWords),
    ("/agent-portraits", NoWords),
    ("/agent-portraits/{id}/content", NoWords),
    ("/agent-schedules", Words(Query)),
    ("/agent-transit", Words(Query)),
    ("/agents/archived", Words(Query)),
    ("/agents/snapshot", Words(Query)),
    ("/agents/{session}", Words(Query)),
    ("/agents/{session}/cost", OwnerOnly(Segment(1))),
    ("/agents/{session}/diff", OwnerOnly(Segment(1))),
    ("/agents/{session}/sessions", OwnerOnly(Segment(1))),
    (
        "/agents/{session}/sessions/{history_id}",
        OwnerOnly(Segment(1)),
    ),
    ("/artifact-catalogs/clarp.form/1", NoWords),
    ("/artifact-catalogs/clarp.form/2", NoWords),
    ("/artifact-types", NoWords),
    ("/artifact-types/{type_id}", NoWords),
    ("/artifacts", Words(Query)),
    ("/artifacts/{*rest}", Words(Artifact(1))),
    ("/attention", Words(Query)),
    ("/attention/inbox", Words(Query)),
    ("/audio-central/status", OwnerOnly(Nobody)),
    ("/audio/", OwnerOnly(Nobody)),
    ("/audio/{*name}", OwnerOnly(Nobody)),
    ("/automation-settings", NoWords),
    ("/avatar-settings", NoWords),
    ("/avatars/{agent}", NoWords),
    ("/backend-auth", NoWords),
    ("/backend-usage", NoWords),
    ("/background-jobs", Words(Query)),
    ("/background-jobs/{job_id}", Words(Query)),
    ("/calls", Words(Query)),
    ("/calls/ring", Words(Query)),
    ("/calls/ring/device", Words(Query)),
    ("/calls/ring/live", OwnerOnly(Nobody)),
    ("/calls/ring/settings", NoWords),
    ("/cartesia-voice-preview", NoWords),
    ("/cartesia-voices", NoWords),
    ("/client-log", NoWords),
    ("/clips/message", Words(Query)),
    ("/clips/recoverable", Words(Query)),
    ("/clips/{clip}/complete.mp3", OwnerOnly(Clip(1))),
    ("/clips/{clip}/stream", OwnerOnly(Clip(1))),
    // Configuration and status carry no conversation content. Only
    // operators can see the arguments awaiting their approval.
    ("/connectors", NoWords),
    ("/connectors/{id}", NoWords),
    ("/connectors/{id}/{action}", NoWords),
    ("/connectors/{id}/approvals", OwnerOnly(Nobody)),
    ("/controller-actions", Words(Query)),
    ("/controller-actions/audit", Words(Query)),
    ("/controller-narration", NoWords),
    ("/coordination-settings", NoWords),
    ("/dashboards", OwnerOnly(Nobody)),
    ("/dashboards/{id}", OwnerOnly(Nobody)),
    ("/dashboards/{id}/assets/{*path}", OwnerOnly(Nobody)),
    ("/devices/push-tokens", NoWords),
    ("/diagnostics/health", NoWords),
    ("/diagnostics/settings", NoWords),
    ("/dirs", OwnerOnly(Nobody)),
    ("/events", Stream),
    ("/favorite-paths", NoWords),
    ("/goal-ledger", Words(Plan)),
    ("/goal-ledger/delegations", Words(Query)),
    ("/harness-providers", NoWords),
    ("/harness-providers/models", NoWords),
    ("/heartbeat/settings", NoWords),
    ("/herald/settings", NoWords),
    ("/host/activity", OwnerOnly(Nobody)),
    ("/host/start", NoWords),
    ("/hotseat/desk", NoWords),
    ("/hotseat/status", NoWords),
    ("/icon.png", NoWords),
    ("/intentions", OwnerOnly(Nobody)),
    ("/intentions/{id}", OwnerOnly(Nobody)),
    ("/janitor-policy", NoWords),
    ("/janitor-runs/{*rest}", Words(Query)),
    ("/janitor-triggers", Words(Query)),
    ("/janitor-triggers/preview", Words(Query)),
    ("/janitors", Words(Query)),
    ("/janitors/{session}", Words(Segment(1))),
    ("/janitors/{session}/{action}", Words(Segment(1))),
    ("/judgments/settings", NoWords),
    ("/lane-settings", NoWords),
    ("/launch-directories", NoWords),
    ("/live", Words(Query)),
    ("/location", NoWords),
    ("/log", Words(Query)),
    ("/log-row", Words(Query)),
    ("/search", Words(Query)),
    ("/notification-settings", NoWords),
    ("/send-settings", NoWords),
    ("/managed-skills", NoWords),
    ("/manifest.json", NoWords),
    ("/mcp/loaded", Words(Query)),
    ("/media", Words(Query)),
    ("/media/", OwnerOnly(Nobody)),
    ("/media/deleted", Words(Query)),
    ("/media/{*asset_id}", OwnerOnly(Media(1))),
    ("/message-tool-details", Words(Query)),
    ("/network/relay", NoWords),
    ("/notification-avatars/{agent}", NoWords),
    ("/oracle/calls/status", Words(Query)),
    ("/oracle/contact", Words(Query)),
    ("/oracle/delegations", Words(Query)),
    ("/oracle/handoff", Words(Query)),
    ("/oracle/primary", NoWords),
    ("/oracle/status", Words(Query)),
    ("/oracle/v2", OwnerOnly(Nobody)),
    ("/oracle/voice-provider", NoWords),
    ("/orchestrator/decisions", Words(Query)),
    ("/orchestrator/settings", NoWords),
    ("/paired-devices", NoWords),
    ("/pairing/identity", NoWords),
    ("/past-sessions", OwnerOnly(Nobody)),
    ("/peers", NoWords),
    ("/peers/snapshot", Words(Query)),
    ("/persona-avatars/{id}", NoWords),
    ("/personalities/settings", NoWords),
    ("/text-turn-ack/settings", NoWords),
    ("/pinned-artifacts", Words(Query)),
    ("/podcast-history", Words(Query)),
    ("/podcast-history/sources", Words(Query)),
    ("/remote-action", NoWords),
    ("/server-info", NoWords),
    ("/server-terminal", OwnerOnly(Nobody)),
    ("/server-update", NoWords),
    ("/skills/loaded", Words(Query)),
    ("/static/", NoWords),
    ("/static/{*path}", NoWords),
    ("/status", Words(Query)),
    ("/stt/stream", OwnerOnly(Query)),
    ("/styles.css", NoWords),
    ("/sw.js", NoWords),
    ("/task-plan", Words(Query)),
    ("/task-plan/document", Words(Plan)),
    ("/task-plans", Words(Query)),
    ("/teams", Words(Query)),
    ("/teams/{id}/messages", Words(Query)),
    ("/terminal/{*named}", OwnerOnly(Segment(1))),
    ("/tool-explanations/settings", NoWords),
    ("/tool-explanations/stats", NoWords),
    ("/transcribe/live", OwnerOnly(Query)),
    ("/transcription-audio", OwnerOnly(Nobody)),
    ("/transcription-capabilities", NoWords),
    ("/transcription-guidance", NoWords),
    ("/transcription-providers", NoWords),
    ("/transcription/discover", NoWords),
    ("/tts/providers", NoWords),
    ("/turn-queue", Words(Query)),
    ("/viz", NoWords),
    ("/vocab/assignments", OwnerOnly(Nobody)),
    ("/vocab/budgets", NoWords),
    ("/vocab/packs", OwnerOnly(Nobody)),
    ("/vocab/preview", OwnerOnly(Nobody)),
    ("/vocab/profile", OwnerOnly(Nobody)),
    ("/vocab/profiles", OwnerOnly(Nobody)),
    ("/vocab/run", OwnerOnly(Nobody)),
    ("/vocab/runs", OwnerOnly(Nobody)),
    ("/vocab/terms", OwnerOnly(Nobody)),
    ("/voice-catalog", NoWords),
    ("/voice-events", Words(Query)),
    ("/voice-events/utterances", Words(Query)),
    ("/voice-humanness", NoWords),
    ("/voice-preview", NoWords),
    ("/voices", NoWords),
];

/// Looks up the privacy class declared for `route`; `None` for undeclared routes.
pub fn class_of(route: &str) -> Option<Class> {
    CLASSES
        .iter()
        .find(|(path, _)| *path == route)
        .map(|(_, class)| *class)
}

/// Fail-closed privacy class for `route`: undeclared routes default to `OwnerOnly(Nobody)`.
pub fn effective_class(route: &str) -> Class {
    class_of(route).unwrap_or(OwnerOnly(Nobody))
}

/// Sentinel indicating a clip or asset could not be mapped to any known agent.
pub const UNKNOWN_AGENT: &str = "\0unknown";

/// Classification of the agents referenced by a request.
#[derive(Debug, PartialEq, Eq)]
pub enum About {
    /// Request names no agent (or an unresolvable resource).
    Nobody,
    /// Request names only agents the reader is permitted to read.
    Readable,
    /// Request names an agent withheld from the reader, carrying its persona.
    Withheld(String),
}

/// Percent-decodes a single URL path segment while preserving literal `+` characters.
pub fn percent_decode_segment(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Splits a URL path into percent-decoded segments after stripping any leading `/`.
pub fn path_segments(path: &str) -> Vec<String> {
    path.trim_start_matches('/')
        .split('/')
        .map(percent_decode_segment)
        .collect()
}

/// Evaluates whether the collected target agent identifiers in `asked` name any withheld
/// agent, resolving its display persona via `resolve_persona`.
pub fn evaluate_named(
    asked: &[String],
    withheld: &Withheld,
    resolve_persona: impl Fn(&str) -> Option<String>,
) -> About {
    if asked.iter().any(|agent| agent == UNKNOWN_AGENT) {
        return About::Nobody;
    }
    let non_empty: Vec<&str> = asked
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(persona) = non_empty
        .iter()
        .filter(|agent| withheld.has(agent))
        .find_map(|agent| resolve_persona(agent))
    {
        return About::Withheld(persona);
    }
    if non_empty.is_empty() {
        About::Nobody
    } else {
        About::Readable
    }
}
