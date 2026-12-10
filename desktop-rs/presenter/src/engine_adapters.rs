//! Adapters implementing presenter read ports for `clarp_engine::Engine`.

use clarp_core::hosts::SavedHost;
use clarp_core::intentions::{IntentionFilter, IntentionItem, IntentionsSummary};
use clarp_core::json::Object;
use clarp_core::notify_events::Settings as NotifyEventSettings;
use clarp_core::stories::AgentStoryGroup;
use clarp_core::transit::Flow as TransitFlow;
use clarp_engine::Engine;
use clarp_engine::transit::Options as TransitOptions;
use serde_json::Value;

use crate::ports::{
    BadgeSummaryPort, IntentionsDataPort, ProcessesDataPort, ProfileDataPort, SavedHostsPort,
    TeamsDataPort, UpdatesDataPort,
};

impl ProfileDataPort for Engine {
    fn chat_name(&self, session: &str) -> String {
        Engine::chat_name(self, session)
    }

    fn backend_options(&self) -> Vec<Value> {
        Engine::backend_options(self)
    }

    fn models_for_backend(&self, backend: &str) -> Vec<Value> {
        Engine::models_for_backend(self, backend)
    }

    fn efforts_for_model(&self, backend: &str, model: &str) -> Vec<Value> {
        Engine::efforts_for_model(self, backend, model)
    }

    fn profile_task_plan(&self) -> &Object {
        Engine::profile_task_plan(self)
    }

    fn profile_prompts(&self) -> &[Value] {
        Engine::profile_prompts(self)
    }

    fn profile_heartbeat(&self) -> &Object {
        Engine::profile_heartbeat(self)
    }

    fn team_name_by_id(&self, team_id: &str) -> String {
        Engine::team_name_by_id(self, team_id)
    }

    fn available_mcp_servers(&self) -> &[Value] {
        Engine::available_mcp_servers(self)
    }

    fn notification_settings_for(&self, session: &str) -> Option<(&NotifyEventSettings, String)> {
        Engine::notification_settings_for(self, session)
    }

    fn artifacts_for_session(&self, session: &str) -> Vec<Value> {
        Engine::artifacts_for_session(self, session)
    }

    fn profile_loading(&self) -> bool {
        Engine::profile_loading(self)
    }

    fn profile_prompts_loading(&self) -> bool {
        Engine::profile_prompts_loading(self)
    }

    fn profile_prompts_have_more(&self) -> bool {
        Engine::profile_prompts_have_more(self)
    }

    fn profile_prompts_offered(&self) -> bool {
        Engine::profile_prompts_offered(self)
    }

    fn chat_hidden_coordination(&self, session: &str) -> bool {
        Engine::chat_hidden_coordination(self, session)
    }

    fn chat_coordination_choice(&self, session: &str) -> String {
        Engine::chat_coordination_choice(self, session)
    }

    fn chat_activity_choice(&self, session: &str) -> Option<i32> {
        Engine::chat_activity_choice(self, session)
    }

    fn chat_view_offered(&self, session: &str) -> bool {
        Engine::chat_view_offered(self, session)
    }

    fn chat_view_menu_value(&self, session: &str) -> &'static str {
        Engine::chat_view_menu_value(self, session)
    }

    fn chat_view_conversation(&self, session: &str) -> bool {
        Engine::chat_view_conversation(self, session)
    }

    fn profile_error(&self) -> &str {
        Engine::profile_error(self)
    }

    fn transit_offered(&self, session: &str) -> bool {
        Engine::transit_offered(self, session)
    }

    fn transit_options(&self, session: &str) -> TransitOptions {
        Engine::transit_options(self, session)
    }

    fn transit_flow(&self, session: &str) -> TransitFlow {
        Engine::transit_flow(self, session)
    }

    fn transit_blocked(&self, session: &str) -> bool {
        Engine::transit_blocked(self, session)
    }

    fn transit_carries_tools(&self, session: &str) -> bool {
        Engine::transit_carries_tools(self, session)
    }
}

impl UpdatesDataPort for Engine {
    fn attention_items(&self) -> &[Value] {
        Engine::attention_items(self)
    }

    fn attention_count(&self) -> usize {
        Engine::attention_count(self)
    }

    fn background_jobs(&self) -> &[Value] {
        Engine::background_jobs(self)
    }

    fn update_artifacts(&self) -> &[Value] {
        Engine::update_artifacts(self)
    }

    fn story_groups(&self) -> Vec<AgentStoryGroup> {
        Engine::story_groups(self)
    }

    fn update_action_pending(&self, kind: &str, id: &str) -> bool {
        Engine::update_action_pending(self, kind, id)
    }

    fn background_job_progress(&self, job: &Object) -> f64 {
        Engine::background_job_progress(self, job)
    }

    fn artifact_is_viewable_report(&self, artifact: &Object) -> bool {
        Engine::artifact_is_viewable_report(self, artifact)
    }

    fn updates_loading(&self) -> bool {
        Engine::updates_loading(self)
    }

    fn updates_error(&self) -> &str {
        Engine::updates_error(self)
    }
}

impl TeamsDataPort for Engine {
    fn teams(&self) -> &[Value] {
        Engine::teams(self)
    }

    fn selected_team_id(&self) -> &str {
        Engine::selected_team_id(self)
    }

    fn team(&self, team_id: &str) -> Option<&Object> {
        Engine::team(self, team_id)
    }

    fn team_messages(&self) -> &[Value] {
        Engine::team_messages(self)
    }

    fn agent_name_by_id(&self, agent_id: &str) -> String {
        Engine::agent_name_by_id(self, agent_id)
    }

    fn team_agent_choices(&self) -> Vec<Value> {
        Engine::team_agent_choices(self)
    }

    fn teams_loading(&self) -> bool {
        Engine::teams_loading(self)
    }

    fn teams_error(&self) -> &str {
        Engine::teams_error(self)
    }
}

impl ProcessesDataPort for Engine {
    fn background_jobs(&self) -> &[Value] {
        Engine::background_jobs(self)
    }

    fn job_detail(&self, job_id: &str) -> Option<&Result<Object, String>> {
        Engine::job_detail(self, job_id)
    }

    fn agent_processes(&self, session: &str) -> Option<Object> {
        Engine::agent_processes(self, session)
    }

    fn chat_name(&self, session: &str) -> String {
        Engine::chat_name(self, session)
    }

    fn job_outcome(&self, job_id: &str) -> &str {
        Engine::job_outcome(self, job_id)
    }

    fn stop_notice(&self, session: &str) -> String {
        Engine::stop_notice(self, session)
    }
}

impl IntentionsDataPort for Engine {
    fn chat_name(&self, session: &str) -> String {
        Engine::chat_name(self, session)
    }

    fn filtered_intentions(&self) -> Vec<&IntentionItem> {
        Engine::filtered_intentions(self)
    }

    fn filtered_uncaptured_intentions(&self) -> Vec<&IntentionItem> {
        Engine::filtered_uncaptured_intentions(self)
    }

    fn uncaptured_count(&self) -> usize {
        Engine::uncaptured_intentions(self).len()
    }

    fn intentions_summary(&self) -> &IntentionsSummary {
        Engine::intentions_summary(self)
    }

    fn selected_intention_id(&self) -> &str {
        Engine::selected_intention_id(self)
    }

    fn selected_intention(&self) -> Option<&IntentionItem> {
        Engine::selected_intention(self)
    }

    fn intentions_filter(&self) -> IntentionFilter {
        Engine::intentions_filter(self)
    }

    fn intentions_query(&self) -> &str {
        Engine::intentions_query(self)
    }

    fn intentions_loading(&self) -> bool {
        Engine::intentions_loading(self)
    }

    fn intentions_mutating(&self) -> bool {
        Engine::intentions_mutating(self)
    }

    fn intentions_error(&self) -> &str {
        Engine::intentions_error(self)
    }

    fn intentions_notice(&self) -> &str {
        Engine::intentions_notice(self)
    }

    fn intentions_evidence_gate(&self) -> Option<(&str, &str)> {
        Engine::intentions_evidence_gate(self)
    }
}

impl BadgeSummaryPort for Engine {
    fn active_session_artifact_count(&self, session: &str) -> usize {
        if session.is_empty() {
            0
        } else {
            Engine::artifact_count_for_session(self, session)
        }
    }

    fn attention_count(&self) -> usize {
        Engine::attention_count(self)
    }

    fn intentions_attention_count(&self) -> usize {
        Engine::intentions_attention_count(self)
    }
}

impl SavedHostsPort for Engine {
    fn base_url(&self) -> &str {
        Engine::base_url(self)
    }

    fn saved_hosts(&self) -> Vec<SavedHost> {
        Engine::saved_hosts(self)
    }
}
