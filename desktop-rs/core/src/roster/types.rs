// i18n-screen: chat list

use serde_json::{Value, json};

use crate::jobs::{JobTracker, is_sub_agent};
use crate::json::{self, Object};
use crate::list_ops::ListOp;
use crate::protocol::display_name;
use crate::time_format::compact_duration;
use crate::tr;
use super::Roster;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    AgentId,
    Session,
    Name,
    Backend,
    WorkingDirectory,
    Model,
    Effort,
    AvatarUrl,
    AvatarSymbol,
    State,
    StatusText,
    LastMessage,
    LastCompletedMessage,
    LastActivity,
    ConversationId,
    HeadRevision,
    ContextTokens,
    ContextWindow,
    QueueCount,
    Alive,
    Busy,
    Focused,
    Muted,
    HeartbeatEnabled,
    Schedules,
    McpServers,
    Unread,
    ParentAgentId,
    AgentRole,
    HelperState,
    ChildCount,
    RunningChildren,
    BackgroundJobCount,
    SubAgentCount,
    ProcessCount,
}

pub const ALL_ROLES: [Role; 35] = [
    Role::AgentId, Role::Session, Role::Name, Role::Backend, Role::WorkingDirectory, Role::Model,
    Role::Effort, Role::AvatarUrl, Role::AvatarSymbol, Role::State, Role::StatusText,
    Role::LastMessage, Role::LastCompletedMessage, Role::LastActivity, Role::ConversationId,
    Role::HeadRevision, Role::ContextTokens, Role::ContextWindow, Role::QueueCount, Role::Alive,
    Role::Busy, Role::Focused, Role::Muted, Role::HeartbeatEnabled,
    Role::Schedules, Role::McpServers, Role::Unread, Role::ParentAgentId, Role::AgentRole,
    Role::HelperState, Role::ChildCount, Role::RunningChildren, Role::BackgroundJobCount,
    Role::SubAgentCount, Role::ProcessCount,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    CountChanged,
}

/// What patching or replacing one row did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowChange {
    /// The row holds the change (or already held it).
    Applied,
    /// The list has no row of that session.
    NotHeld,
    /// The row was put away or taken back: it belongs to the other list,
    /// and the lists' counts changed. Nothing was changed here.
    Moved,
}

/// One roster row exactly as views see it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AgentRow {
    pub agent_id: String,
    pub session: String,
    pub name: String,
    pub backend: String,
    pub working_directory: String,
    pub model: String,
    pub model_label: String,
    pub effort: String,
    pub avatar_url: String,
    pub avatar_symbol: String,
    pub state: String,
    pub status_text: String,
    pub last_message: String,
    /// The Host's preview parts of the last message (`chat_preview::line`).
    pub last_message_preview: Option<Object>,
    pub last_completed_message: String,
    pub last_activity: i64,
    /// The running turn's start (epoch ms), or None: idle, or an older Host.
    pub turn_started_at: Option<i64>,
    /// When the running turn stalled (epoch ms) while the Host offers Stop
    /// for it (`stall::stop_offered`), else None.
    pub stalled_since: Option<i64>,
    /// Why the agent cannot answer now (#918), or None: it can, or the
    /// Host is out of reach (and not updating).
    pub availability: Option<crate::availability::Availability>,
    pub conversation_id: String,
    pub head_revision: i64,
    pub context_tokens: Option<i64>,
    pub context_window: i64,
    pub queue_count: i32,
    pub queue_paused: bool,
    pub alive: bool,
    pub busy: bool,
    pub focused: bool,
    pub muted: bool,
    pub heartbeat_enabled: bool,
    pub schedules: Vec<Value>,
    pub mcp_servers: Vec<Value>,
    pub unread: bool,
    pub parent_agent_id: String,
    pub agent_role: String,
    /// The chat was a helper's (`helper_chat`, Host contract 177).
    pub helper_chat: bool,
    pub helper_state: String,
    pub child_count: i32,
    pub running_children: i32,
    pub background_job_count: i32,
    pub sub_agent_count: i32,
    pub process_count: i32,
    /// The Host's name in a merged list of several Hosts, else empty.
    pub host: String,
    /// "Moved to <Host>" for an agent that moved (Host contract 125).
    pub moved: String,
}

impl AgentRow {
    /// The chat list's line for the last message, in the app's language:
    /// the Host's preview parts worded here, else its English line.
    pub fn preview(&self) -> String {
        self.last_message_preview.as_ref().and_then(crate::chat_preview::line).unwrap_or_else(|| self.last_message.clone())
    }

    /// A helper's chat: its role is `helper`, or the Host says the chat was
    /// a helper's (`helper_chat`, contract 177).
    pub fn is_helpers_chat(&self) -> bool {
        self.agent_role == "helper" || self.helper_chat
    }
}

pub type Op = ListOp<AgentRow, Role, Signal>;


/// What the process popover lists for one agent: active `jobs` and running
/// `helpers`, plus the counts behind the list and header indicators.
pub fn describe_agent_processes(roster: &Roster, jobs: &JobTracker, session: &str, now_ms: i64) -> Option<Object> {
    let agent = roster.find(session)?;
    let job_rows: Vec<Value> = if jobs.loaded() {
        jobs.active_jobs(&agent.agent_id, &agent.session)
            .into_iter()
            .map(|job| {
                let started = json::integer(job, "started_at");
                let heartbeat = json::integer(job, "heartbeat_at");
                let sub_agent = is_sub_agent(job);
                let mut title = json::string(job, "title").trim().to_owned();
                if title.is_empty() {
                    title = if sub_agent {
                        // i18n: chat list and processes, title of a helper agent that has none of its own (noun)
                        tr!("Sub-agent")
                    } else {
                        // i18n: chat list and processes, title of a background job that has none of its own (noun)
                        tr!("Background job")
                    };
                }
                json!({
                    "jobId": json::string(job, "job_id"),
                    "kind": json::string(job, "kind"),
                    "subAgent": sub_agent,
                    "title": title,
                    "detail": json::string(job, "detail"),
                    "status": json::string(job, "status"),
                    "elapsed": if started > 0 { compact_duration(now_ms - started) } else { String::new() },
                    "heartbeat": if heartbeat > 0 { format!("{} ago", compact_duration(now_ms - heartbeat)) } else { String::new() },
                })
            })
            .collect()
    } else {
        Vec::new()
    };
    let helper_rows: Vec<Value> = roster
        .helpers_of(&agent.agent_id)
        .into_iter()
        .filter(|h| h.helper_running())
        .map(|helper| {
            json!({
                "session": helper.session,
                "name": display_name(helper),
                "statusText": helper.status_text,
                "state": roster.display_state(&helper.session).unwrap_or_default(),
            })
        })
        .collect();
    let counts = roster.job_counts(agent);
    json!({
        "jobs": job_rows,
        "helpers": helper_rows,
        "jobCount": counts.total,
        "subAgentCount": counts.sub_agents,
        "runningChildren": roster.running_children(agent),
        "total": roster.running_work(agent),
    })
    .as_object()
    .cloned()
}

/// How well a quick-switcher row matches `needle` (C++ `matchingAgents`):
/// the exact name, then a name that starts with it, then one with a word
/// starting with it, then any name containing it, then the session. Enter
/// opens the first row, so typing "Ada" must open Ada, not a more recently
/// active Adam; rows keep their recency order within a rank.
pub fn switcher_rank(name: &str, session: &str, needle: &str) -> u8 {
    let (name, needle) = (name.to_lowercase(), needle.trim().to_lowercase());
    if name == needle {
        return 0;
    }
    if name.starts_with(&needle) {
        return 1;
    }
    let word_start = name.match_indices(&needle).any(|(at, _)| at > 0 && name[..at].chars().next_back().is_some_and(|c| !c.is_alphanumeric()));
    if word_start {
        2
    } else if name.contains(&needle) {
        3
    } else if session.to_lowercase().contains(&needle) {
        4
    } else {
        5
    }
}

