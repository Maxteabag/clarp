//! Typed snapshot row and activity structs serialized directly to JSON bytes
//! without constructing intermediate `serde_json::Value` `IndexMap` trees.

use std::borrow::Cow;

use serde::Serialize;
use serde_json::{Map, Value};

/// Typed activity object matching `wire::activity` + `mark_stall` for direct serialization.
#[derive(Debug, Serialize)]
pub(crate) struct WireActivity {
    #[serde(rename = "type")]
    pub kind_tag: &'static str,
    pub agent_id: String,
    pub session: String,
    pub persona: String,
    pub kind: Cow<'static, str>,
    pub phase: &'static str,
    pub action: Cow<'static, str>,
    pub state: &'static str,
    pub status: &'static str,
    pub summary: Cow<'static, str>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub tool: Cow<'static, str>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub file_path: Cow<'static, str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_started_ms: Option<i64>,
    pub ts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<&'static str>,
    #[serde(flatten)]
    pub provenance: Map<String, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_action: Option<&'static str>,
}

/// Typed tool info inside `live_activity`.
#[derive(Debug, Serialize)]
pub(crate) struct WireLiveTool {
    pub name: String,
    pub call_id: String,
    pub label: String,
    pub category: &'static str,
    pub item_id: String,
    pub started_at_ms: i64,
}

/// Typed `live_activity` object matching `wire::summary` + `mark_stall`.
#[derive(Debug, Serialize)]
pub(crate) struct WireLiveActivity {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headline: Option<Cow<'static, str>>,
    pub since_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_started_ms: Option<i64>,
    pub running_tools: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<WireLiveTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_action: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub(crate) struct WireInteractionCapabilities {
    pub can_chat: bool,
    pub can_inspect: bool,
    pub can_restart: bool,
    pub can_voice_target: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct WireBackgroundJobs {
    pub count: usize,
    pub sub_agents: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct WireWorkingWith {
    pub agent_id: String,
    pub name: String,
}

/// Full typed agent snapshot row serialized directly to JSON bytes without constructing
/// per-row `serde_json::Value` `IndexMap` DOM trees.
#[derive(Debug, Serialize)]
pub(crate) struct WireAgentRow {
    pub agent_id: String,
    pub session: String,
    pub persona: String,
    pub backend: &'static str,
    pub cwd: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_label: Option<String>,
    pub effort: String,
    pub voice_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_symbol: Option<String>,
    pub avatar_url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_generation_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp_servers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heartbeat_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub muted: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snoozed_until: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quiet: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_by: Option<crate::fleet::ArchivedBy>,
    pub created_at: i64,
    pub role: String,
    pub is_janitor: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helper_state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub child_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub running_children: Option<usize>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub team_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedules: Option<&'static [(); 0]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal: Option<Value>,
    pub call_mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interaction_capabilities: Option<WireInteractionCapabilities>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_message: Option<String>,
    #[serde(skip_serializing_if = "Value::is_null")]
    pub last_message_preview: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_completed_message: Option<String>,
    pub alive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub busy: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub focused: Option<bool>,
    pub latest_state: String,
    pub latest_state_ts: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_started_at: Option<i64>,
    pub last_activity: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_turn_end: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub activity: Option<WireActivity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_activity: Option<Option<WireLiveActivity>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compacting: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_compaction: Option<Option<clarp_kernel::compaction::LastCompaction>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_turn_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queued_turn_revision: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue_paused: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_quota: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_quota: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background_jobs: Option<WireBackgroundJobs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agy_home: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agy_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_speech: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub readers: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub helper_chat: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_since: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_action: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved: Option<Option<clarp_kernel::agent_moves::Mark>>,
    pub coordination_visibility: clarp_kernel::hidden_coordination::Visibility,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordination_override: Option<clarp_kernel::hidden_coordination::Visibility>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_fork: Option<bool>,
    pub chat_view: clarp_kernel::chat_view::View,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_audience: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_with: Option<WireWorkingWith>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub availability: Option<crate::availability::Availability>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transit: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_call_available: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub voice_profile: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_decision_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pending_decision_count: Option<usize>,
}
