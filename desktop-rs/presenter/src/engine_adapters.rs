//! Adapters implementing presenter read ports for `clarp_engine::Engine`.

use clarp_core::dashboards::{DashboardDetail, DashboardSummary};
use clarp_core::host_mode::RoutingProfile;
use clarp_core::hosts::SavedHost;
use clarp_core::intentions::{IntentionFilter, IntentionItem, IntentionsSummary};
use clarp_core::json::Object;
use clarp_core::live::LiveView;
use clarp_core::notify_events::Settings as NotifyEventSettings;
use clarp_core::protocol::{Agent, Message};
use clarp_core::stories::AgentStoryGroup;
use clarp_core::transit::Flow as TransitFlow;
use clarp_engine::Engine;
use clarp_engine::publications::{Publication, State as PublicationsState};
use clarp_engine::transit::Options as TransitOptions;
use serde_json::Value;

use crate::ports::{
    ArtifactsLibraryDataPort, BadgeSummaryPort, DashboardsDataPort, IntentionsDataPort,
    LaunchDataPort, LiveDataPort, MentionDataPort, ProcessesDataPort, ProfileDataPort,
    PublicationsDataPort, QuickSummonDataPort, SavedHostsPort, StoriesDataPort, TeamsDataPort,
    UpdatesDataPort,
};

impl ProfileDataPort for Engine {
    fn tier_picker(&self, session: &str) -> Option<crate::mentions::ModelPopoverProjection> {
        let agent = self.roster().find(session)?;
        self.uses_tiers(session, &agent.backend).then(|| {
            crate::mentions::project_model_popover_for_session(
                self, session, false, &agent.backend, &agent.model, &agent.effort,
            )
        })
    }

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

impl ArtifactsLibraryDataPort for Engine {
    fn update_artifacts(&self) -> &[Value] {
        Engine::update_artifacts(self)
    }

    fn chat_name(&self, session: &str) -> String {
        Engine::chat_name(self, session)
    }

    fn update_action_pending(&self, kind: &str, id: &str) -> bool {
        Engine::update_action_pending(self, kind, id)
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

impl MentionDataPort for Engine {
    fn tiers(&self, session: &str) -> Vec<clarp_core::catalog::Tier> {
        self.session_tiers(session).to_vec()
    }

    fn uses_tiers(&self, session: &str, backend: &str) -> bool {
        Engine::uses_tiers(self, session, backend)
    }

    fn tier_services(&self) -> Vec<Value> {
        self.backend_options()
    }

    fn roster_agents(&self) -> &[Agent] {
        self.roster().agents()
    }

    fn selected_session(&self) -> &str {
        Engine::selected_session(self)
    }

    fn last_backend(&self) -> String {
        Engine::last_backend(self)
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

    fn is_managed_host(&self, session: &str) -> bool {
        Engine::is_managed_session(self, session)
    }

    fn routing_profiles(&self, session: &str) -> Vec<RoutingProfile> {
        Engine::routing_profiles_for_session(self, session)
    }
}

impl LaunchDataPort for Engine {
    fn launch_tiers(&self) -> &[clarp_core::catalog::Tier] {
        self.session_tiers("")
    }

    fn managed(&self) -> bool {
        self.is_managed_host()
    }
    fn session_tier_label(&self, agent: &Agent) -> Option<String> {
        Engine::session_tier_label(self, agent)
    }
    fn connected(&self) -> bool {
        Engine::connected(self)
    }

    fn error(&self) -> &str {
        Engine::error(self)
    }

    fn last_backend(&self) -> String {
        Engine::last_backend(self)
    }

    fn last_working_directory(&self) -> String {
        Engine::last_working_directory(self)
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

    fn matching_contacts(&self, query: &str) -> Vec<Value> {
        Engine::matching_contacts(self, query)
    }

    fn roster_agents(&self) -> &[Agent] {
        self.roster().agents()
    }

    fn starting_contact(&self) -> String {
        Engine::starting_contact(self)
    }

    fn launch_directories(&self) -> &[Value] {
        Engine::launch_directories(self)
    }

    fn launch_directories_loading(&self) -> bool {
        Engine::launch_directories_loading(self)
    }

    fn model_catalog_pending(&self) -> bool {
        Engine::model_catalog_pending(self)
    }

    fn keyboard_focus(&self) -> bool {
        clarp_core::prefs::keyboard_focus(self.settings())
    }

    fn directory_suggestions(&self) -> Vec<String> {
        Engine::directory_suggestions(self)
    }

    fn favorite_paths(&self) -> Vec<String> {
        Engine::favorite_paths(self)
    }

    fn available_mcp_servers(&self) -> &[Value] {
        Engine::available_mcp_servers(self)
    }

    fn backend_supports_resume(&self, backend: &str) -> bool {
        Engine::backend_supports_resume(self, backend)
    }

    fn backend_supports_fork(&self, backend: &str) -> bool {
        Engine::backend_supports_fork(self, backend)
    }

    fn past_sessions(&self) -> &[Value] {
        Engine::past_sessions(self)
    }

    fn past_sessions_loading(&self) -> bool {
        Engine::past_sessions_loading(self)
    }
}

impl PublicationsDataPort for Engine {
    fn chat_name(&self, session: &str) -> String {
        Engine::chat_name(self, session)
    }

    fn publications_state(&self, session: &str) -> PublicationsState {
        Engine::publications_state(self, session)
    }

    fn publications(&self, session: &str) -> &[Publication] {
        Engine::publications(self, session)
    }

    fn artifact_status(&self, artifact_id: &str) -> &str {
        Engine::artifact_status(self, artifact_id)
    }

    fn publication_image(&self, session: &str, asset_id: &str) -> Option<&str> {
        Engine::publication_image(self, session, asset_id)
    }
}

impl DashboardsDataPort for Engine {
    fn dashboards(&self) -> &[DashboardSummary] {
        Engine::dashboards(self)
    }

    fn selected_dashboard_id(&self) -> &str {
        Engine::selected_dashboard_id(self)
    }

    fn active_dashboard(&self) -> Option<&DashboardDetail> {
        Engine::active_dashboard(self)
    }

    fn dashboards_loading(&self) -> bool {
        Engine::dashboards_loading(self)
    }

    fn dashboard_detail_loading(&self) -> bool {
        Engine::dashboard_detail_loading(self)
    }

    fn dashboard_action_running(&self) -> bool {
        Engine::dashboard_action_running(self)
    }

    fn dashboards_error(&self) -> &str {
        Engine::dashboards_error(self)
    }

    fn dashboards_toast(&self) -> &str {
        Engine::dashboards_toast(self)
    }

    fn dashboards_dir(&self) -> &str {
        Engine::dashboards_dir(self)
    }
}

impl QuickSummonDataPort for Engine {
    fn session_tier_label(&self, agent: &Agent) -> Option<String> {
        Engine::session_tier_label(self, agent)
    }
    fn selected_session(&self) -> &str {
        Engine::selected_session(self)
    }

    fn roster_agents(&self) -> &[Agent] {
        self.roster().agents()
    }

    fn quick_start_backend(&self) -> String {
        Engine::quick_start_backend(self)
    }

    fn backend_options(&self) -> Vec<Value> {
        Engine::backend_options(self)
    }
}

impl StoriesDataPort for Engine {
    fn story_groups(&self) -> Vec<AgentStoryGroup> {
        Engine::story_groups(self)
    }
}

impl LiveDataPort for Engine {
    fn live_active(&self, session: &str) -> bool {
        Engine::live_active(self, session)
    }

    fn live_view(&self, session: &str) -> Option<&LiveView> {
        Engine::live_view(self, session)
    }

    fn tool_explanations_enabled(&self, session: &str) -> bool {
        Engine::tool_explanations_enabled(self, session)
    }

    fn chat_activity_mode(&self, session: &str) -> i32 {
        Engine::chat_activity_mode(self, session)
    }

    fn chat_main_turn_line(&self, session: &str) -> Option<String> {
        Engine::chat_main_turn_line(self, session)
    }

    fn conversation_coordination_hidden(&self, session: &str) -> bool {
        self.conversation(session)
            .and_then(|c| c.coordination())
            .and_then(|e| e.get("hidden"))
            .and_then(|h| h.as_bool())
            .unwrap_or(false)
    }

    fn chat_view_conversation(&self, session: &str) -> bool {
        Engine::chat_view_conversation(self, session)
    }

    fn find_agent(&self, session: &str) -> Option<&Agent> {
        self.roster().find(session)
    }

    fn conversation_rows(&self, session: &str) -> Option<&[Message]> {
        self.conversation(session).map(|c| c.rows())
    }

    fn narrator_active(&self) -> bool {
        self.narrator_enabled() && !self.narrator_unavailable()
    }

    fn explanation_for(&self, session: &str, tool: &Object) -> String {
        Engine::explanation_for(self, session, tool)
    }

    fn log_turn_summary(&self) -> bool {
        Engine::log_turn_summary(self)
    }

    fn read_into(&self) -> bool {
        Engine::read_into(self)
    }
}
