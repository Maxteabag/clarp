//! SOLID Engine-Read Port Traits (Dependency Inversion & Interface Segregation).
//!
//! Each desktop feature presenter depends only on its narrow read-only port
//! trait rather than on the monolithic `Engine` struct or any GUI toolkit.
//! Production code passes `&clarp_engine::Engine` (adapted in
//! [`crate::engine_adapters`]), while headless unit tests inject lightweight
//! in-memory fakes with zero Slint and zero Tokio overhead.

use clarp_core::hosts::SavedHost;
use clarp_core::intentions::{IntentionFilter, IntentionItem, IntentionsSummary};
use clarp_core::json::Object;
use clarp_core::notify_events::Settings as NotifyEventSettings;
use clarp_core::stories::AgentStoryGroup;
use clarp_core::transit::Flow as TransitFlow;
use clarp_engine::transit::Options as TransitOptions;
use serde_json::Value;

/// Generic stateless view-model projector (Single Responsibility / Open-Closed).
pub trait Presenter<Input, Output> {
    fn project(&self, input: Input) -> Output;
}

/// Read-only port for projecting the Agent Profile and Backend Transit picker.
pub trait ProfileDataPort {
    fn chat_name(&self, session: &str) -> String;
    fn backend_options(&self) -> Vec<Value>;
    fn models_for_backend(&self, backend: &str) -> Vec<Value>;
    fn efforts_for_model(&self, backend: &str, model: &str) -> Vec<Value>;
    fn profile_task_plan(&self) -> &Object;
    fn profile_prompts(&self) -> &[Value];
    fn profile_heartbeat(&self) -> &Object;
    fn team_name_by_id(&self, team_id: &str) -> String;
    fn available_mcp_servers(&self) -> &[Value];
    fn notification_settings_for(&self, session: &str) -> Option<(&NotifyEventSettings, String)>;
    fn artifacts_for_session(&self, session: &str) -> Vec<Value>;
    fn profile_loading(&self) -> bool;
    fn profile_prompts_loading(&self) -> bool;
    fn profile_prompts_have_more(&self) -> bool;
    fn profile_prompts_offered(&self) -> bool;
    fn chat_hidden_coordination(&self, session: &str) -> bool;
    fn chat_coordination_choice(&self, session: &str) -> String;
    fn chat_activity_choice(&self, session: &str) -> Option<i32>;
    fn chat_view_offered(&self, session: &str) -> bool;
    fn chat_view_menu_value(&self, session: &str) -> &'static str;
    fn chat_view_conversation(&self, session: &str) -> bool;
    fn profile_error(&self) -> &str;
    fn transit_offered(&self, session: &str) -> bool;
    fn transit_options(&self, session: &str) -> TransitOptions;
    fn transit_flow(&self, session: &str) -> TransitFlow;
    fn transit_blocked(&self, session: &str) -> bool;
    fn transit_carries_tools(&self, session: &str) -> bool;
}

/// Read-only port for projecting the Updates surface (attention, jobs, artifacts, stories).
pub trait UpdatesDataPort {
    fn attention_items(&self) -> &[Value];
    fn attention_count(&self) -> usize;
    fn background_jobs(&self) -> &[Value];
    fn update_artifacts(&self) -> &[Value];
    fn story_groups(&self) -> Vec<AgentStoryGroup>;
    fn update_action_pending(&self, kind: &str, id: &str) -> bool;
    fn background_job_progress(&self, job: &Object) -> f64;
    fn artifact_is_viewable_report(&self, artifact: &Object) -> bool;
    fn updates_loading(&self) -> bool;
    fn updates_error(&self) -> &str;
}

/// Read-only port for projecting the Teams surface and edit dialogs.
pub trait TeamsDataPort {
    fn teams(&self) -> &[Value];
    fn selected_team_id(&self) -> &str;
    fn team(&self, team_id: &str) -> Option<&Object>;
    fn team_messages(&self) -> &[Value];
    fn agent_name_by_id(&self, agent_id: &str) -> String;
    fn team_agent_choices(&self) -> Vec<Value>;
    fn teams_loading(&self) -> bool;
    fn teams_error(&self) -> &str;
}

/// Read-only port for projecting the Processes popover and job output viewer.
pub trait ProcessesDataPort {
    fn background_jobs(&self) -> &[Value];
    fn job_detail(&self, job_id: &str) -> Option<&Result<Object, String>>;
    fn agent_processes(&self, session: &str) -> Option<Object>;
    fn chat_name(&self, session: &str) -> String;
    fn job_outcome(&self, job_id: &str) -> &str;
    fn stop_notice(&self, session: &str) -> String;
}

/// Read-only port for projecting the Intentions surface and detail drawer.
pub trait IntentionsDataPort {
    fn chat_name(&self, session: &str) -> String;
    fn filtered_intentions(&self) -> Vec<&IntentionItem>;
    fn filtered_uncaptured_intentions(&self) -> Vec<&IntentionItem>;
    fn uncaptured_count(&self) -> usize;
    fn intentions_summary(&self) -> &IntentionsSummary;
    fn selected_intention_id(&self) -> &str;
    fn selected_intention(&self) -> Option<&IntentionItem>;
    fn intentions_filter(&self) -> IntentionFilter;
    fn intentions_query(&self) -> &str;
    fn intentions_loading(&self) -> bool;
    fn intentions_mutating(&self) -> bool;
    fn intentions_error(&self) -> &str;
    fn intentions_notice(&self) -> &str;
    fn intentions_evidence_gate(&self) -> Option<(&str, &str)>;
}

/// Read-only port for NavRail reactive badge counts.
pub trait BadgeSummaryPort {
    fn active_session_artifact_count(&self, session: &str) -> usize;
    fn attention_count(&self) -> usize;
    fn intentions_attention_count(&self) -> usize;
}

/// Read-only port for saved Host projection in the Connection dialog.
pub trait SavedHostsPort {
    fn base_url(&self) -> &str;
    fn saved_hosts(&self) -> Vec<SavedHost>;
}
