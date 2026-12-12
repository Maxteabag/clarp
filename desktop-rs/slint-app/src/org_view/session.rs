//! Organization UI state belongs to one sign-in, even if that user later
//! signs back in to the same origin. Network and keyring results may already
//! be queued on the event loop when the user leaves the account.

use std::cell::Cell;

use slint::ComponentHandle;
use tokio::{runtime::Handle, task::JoinHandle};

use super::{OrgState, STATE, cancel_managed_login, rooms};
use crate::{AppWindow, OrgBridge, OrgGovBridge};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Session(u64);

thread_local! {
    static ACTIVE: Cell<Session> = const { Cell::new(Session(0)) };
}

pub(super) fn current() -> Session {
    ACTIVE.with(Cell::get)
}

pub(super) fn spawn<F>(runtime: Handle, work: impl FnOnce(Session) -> F) -> JoinHandle<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    runtime.spawn(work(current()))
}

impl Session {
    pub(super) fn deliver(self, update: impl FnOnce(AppWindow) + Send + 'static) {
        let _ = slint::invoke_from_event_loop(move || {
            if current() == self && let Some(window) = crate::window() {
                update(window);
            }
        });
    }
}

/// Health and policy refreshes can both publish a profile. The more recent
/// request owns the result even when both were made by the same login.
pub(super) fn begin_profile_read() -> u64 {
    STATE.with(|s| {
        let mut state = s.borrow_mut();
        state.profile_read = state.profile_read.wrapping_add(1);
        state.profile_read
    })
}

pub(super) fn begin_bundle_read() -> (u64, Option<String>) {
    STATE.with(|s| {
        let mut state = s.borrow_mut();
        state.bundle_read = state.bundle_read.wrapping_add(1);
        (state.bundle_read, state.bundle_etag.clone())
    })
}

pub(super) fn clear_member_data(window: &AppWindow) {
    STATE.with(|s| {
        let mut state = s.borrow_mut();
        state.bundle_read = state.bundle_read.wrapping_add(1);
        state.bundle_etag = None;
        state.gov_skills.clear();
        state.gov_mcp_servers.clear();
        state.routing_profiles.clear();
    });
    clear_administration(&window.global::<OrgBridge>());
    clear_governance(&window.global::<OrgGovBridge>());
}

pub(super) fn reset(window: &AppWindow) {
    ACTIVE.with(|active| active.set(Session(active.get().0.wrapping_add(1))));
    cancel_managed_login(window);
    rooms::clear_session(window);
    STATE.with(|s| {
        let mut state = s.borrow_mut();
        *state = OrgState {
            config: std::mem::take(&mut state.config),
            room_visit: state.room_visit,
            ..OrgState::default()
        };
    });
    let bridge = window.global::<OrgBridge>();
    clear_connection(&bridge);
    clear_workspace(&bridge);
    clear_administration(&bridge);
    clear_governance(&window.global::<OrgGovBridge>());
}

fn clear_connection(bridge: &OrgBridge<'_>) {
    bridge.set_busy(false);
    bridge.set_status_message(Default::default());
    bridge.set_error_message(Default::default());
    bridge.set_server_healthy(false);
    bridge.set_org_public_key(Default::default());
    bridge.set_org_version(Default::default());
    bridge.set_signed_in(false);
    bridge.set_user_id(Default::default());
    bridge.set_user_display_name(Default::default());
    bridge.set_user_email(Default::default());
    bridge.set_user_role(Default::default());
    bridge.set_user_groups_label(Default::default());
    bridge.set_user_admin_groups_label(Default::default());
    bridge.set_device_id(Default::default());
    bridge.set_bootstrap_token(Default::default());
    bridge.set_bootstrap_name(Default::default());
    bridge.set_bootstrap_email(Default::default());
    bridge.set_bootstrap_device("Pod Desktop".into());
    bridge.set_join_input(Default::default());
    bridge.set_join_device("Pod Desktop".into());
    bridge.set_device_user_code(Default::default());
    bridge.set_device_host_name("Personal Pod Host".into());
    bridge.set_device_flow_result(Default::default());
    bridge.set_invite_email(Default::default());
    bridge.set_invite_name(Default::default());
    bridge.set_invite_role("member".into());
    bridge.set_invite_groups(Default::default());
    bridge.set_invite_rooms(Default::default());
    bridge.set_created_invite_code(Default::default());
    bridge.set_created_invite_url(Default::default());
    bridge.set_runner_name(Default::default());
    bridge.set_runner_groups(Default::default());
    bridge.set_created_runner_info(Default::default());
    bridge.set_oidc_enabled(false);
    bridge.set_oidc_issuer_url(Default::default());
    bridge.set_oidc_client_id(Default::default());
    bridge.set_oidc_jwks_uri(Default::default());
    bridge.set_oidc_auth_endpoint(Default::default());
    bridge.set_oidc_token_endpoint(Default::default());
    bridge.set_oidc_group_claim("groups".into());
    bridge.set_oidc_role_map(Default::default());
    bridge.set_scim_token(Default::default());
    bridge.set_scim_new_email(Default::default());
    bridge.set_scim_new_name(Default::default());
    bridge.set_scim_new_role("member".into());
    bridge.set_scim_users(Default::default());
}

fn clear_workspace(bridge: &OrgBridge<'_>) {
    bridge.set_peer_card_summary(Default::default());
    bridge.set_new_room_name(Default::default());
    bridge.set_new_room_kind("group".into());
    bridge.set_new_room_group(Default::default());
    bridge.set_new_room_max_hops("2".into());
    bridge.set_agents_group_filter(Default::default());
    bridge.set_shared_agents(Default::default());
    bridge.set_selected_agent_id(Default::default());
    bridge.set_selected_agent_name(Default::default());
    bridge.set_selected_agent_summary(Default::default());
    bridge.set_selected_agent_meta(Default::default());
    bridge.set_agent_turns(Default::default());
    bridge.set_agent_turn_body(Default::default());
    bridge.set_grad_name(Default::default());
    bridge.set_grad_group(Default::default());
    bridge.set_grad_mode("clean_handoff".into());
    bridge.set_grad_summary(Default::default());
    bridge.set_grad_skills(Default::default());
    bridge.set_grad_transcript(Default::default());
    bridge.set_dlp_report(Default::default());
    bridge.set_artifacts_query(Default::default());
    bridge.set_artifacts_scope("all".into());
    bridge.set_artifacts_group_scope(Default::default());
    bridge.set_artifacts(Default::default());
    bridge.set_selected_artifact_id(Default::default());
    bridge.set_selected_artifact_title(Default::default());
    bridge.set_selected_artifact_meta(Default::default());
    bridge.set_selected_artifact_content(Default::default());
    bridge.set_show_publish_artifact(false);
    bridge.set_pub_art_title(Default::default());
    bridge.set_pub_art_summary(Default::default());
    bridge.set_pub_art_scope("org".into());
    bridge.set_pub_art_type("text/markdown".into());
    bridge.set_pub_art_content(Default::default());
}

fn clear_administration(bridge: &OrgBridge<'_>) {
    bridge.set_directory_users(Default::default());
    bridge.set_new_group_slug(Default::default());
    bridge.set_new_group_name(Default::default());
    bridge.set_new_group_classification("internal".into());
    bridge.set_member_group_slug(Default::default());
    bridge.set_member_user_id(Default::default());
    bridge.set_member_is_admin(false);
    bridge.set_policy_target("org".into());
    bridge.set_policy_group_slug(Default::default());
    bridge.set_policy_classification("internal".into());
    bridge.set_policy_require_local_stt(false);
    bridge.set_policy_denied_tools(Default::default());
    bridge.set_policy_denied_domains(Default::default());
    bridge.set_policy_rule_id(Default::default());
    bridge.set_policy_rule_text(Default::default());
    bridge.set_policy_rule_enforcement("deny".into());
    bridge.set_skill_name(Default::default());
    bridge.set_skill_version("1.0.0".into());
    bridge.set_skill_scope("org".into());
    bridge.set_skill_content(Default::default());
    bridge.set_skills(Default::default());
    bridge.set_bundle_revision(Default::default());
    bridge.set_bundle_classification(Default::default());
    bridge.set_bundle_local_stt(Default::default());
    bridge.set_bundle_signature(Default::default());
    bridge.set_bundle_etag(Default::default());
    bridge.set_bundle_summary(Default::default());
    bridge.set_mcp_servers(Default::default());
    bridge.set_approvals(Default::default());
    bridge.set_approval_note(Default::default());
    bridge.set_mcp_id(Default::default());
    bridge.set_mcp_name(Default::default());
    bridge.set_mcp_transport("streamable_http".into());
    bridge.set_mcp_url(Default::default());
    bridge.set_mcp_command(Default::default());
    bridge.set_mcp_scope("org".into());
    bridge.set_mcp_policy("approved".into());
    bridge.set_mcp_approval_tools(Default::default());
    bridge.set_mcp_auth_header(Default::default());
    bridge.set_mcp_test_server_id(Default::default());
    bridge.set_mcp_test_tool_name(Default::default());
    bridge.set_mcp_test_result(Default::default());
    bridge.set_audit_rows(Default::default());
    bridge.set_audit_limit("100".into());
    bridge.set_audit_verify_status(Default::default());
    bridge.set_audit_verify_ok(false);
}

fn clear_governance(bridge: &OrgGovBridge<'_>) {
    bridge.set_is_org_admin(false);
    bridge.set_is_governance_admin(false);
    bridge.set_discovered_org_name(Default::default());
    bridge.set_discovered_managed_mode(false);
    bridge.set_discovered_oidc_enabled(false);
    bridge.set_discovered_profiles_summary(Default::default());
    bridge.set_managed_host_status(Default::default());
    bridge.set_managed_host_busy(false);
    bridge.set_managed_host_unassigned(false);
    bridge.set_skills_scope_filter("all".into());
    bridge.set_skills_group_filter(Default::default());
    bridge.set_skills_search(Default::default());
    bridge.set_gov_skills(Default::default());
    bridge.set_skill_edit_id(Default::default());
    bridge.set_skill_name(Default::default());
    bridge.set_skill_description(Default::default());
    bridge.set_skill_version("1.0.0".into());
    bridge.set_skill_scope("org".into());
    bridge.set_skill_policy("approved".into());
    bridge.set_skill_enabled(true);
    bridge.set_skill_content(Default::default());
    bridge.set_mcp_scope_filter("all".into());
    bridge.set_mcp_group_filter(Default::default());
    bridge.set_mcp_search(Default::default());
    bridge.set_gov_mcp_servers(Default::default());
    bridge.set_mcp_edit_id(Default::default());
    bridge.set_mcp_id(Default::default());
    bridge.set_mcp_name(Default::default());
    bridge.set_mcp_description(Default::default());
    bridge.set_mcp_transport("streamable_http".into());
    bridge.set_mcp_url(Default::default());
    bridge.set_mcp_command(Default::default());
    bridge.set_mcp_scope("org".into());
    bridge.set_mcp_policy("approved".into());
    bridge.set_mcp_auth_mode("obo_entra".into());
    bridge.set_mcp_enabled(true);
    bridge.set_mcp_allowed_tools(Default::default());
    bridge.set_mcp_approval_tools(Default::default());
    bridge.set_mcp_auth_header(Default::default());
    bridge.set_routing_scope("org".into());
    bridge.set_routing_group_slug(Default::default());
    bridge.set_routing_managed_mode(false);
    bridge.set_routing_gateway_url(Default::default());
    bridge.set_routing_allow_raw_models(false);
    bridge.set_routing_dlp_fallback("pod-private".into());
    bridge.set_routing_profiles(Default::default());
    bridge.set_prof_id(Default::default());
    bridge.set_prof_label(Default::default());
    bridge.set_prof_description(Default::default());
    bridge.set_prof_upstream(Default::default());
    bridge.set_prof_default(false);
    bridge.set_prof_local_only(false);
    bridge.set_managed_hosts(Default::default());
    bridge.set_mh_name(Default::default());
    bridge.set_mh_url(Default::default());
    bridge.set_mh_user_id(Default::default());
    bridge.set_mh_group_slug(Default::default());
    bridge.set_mh_token(Default::default());
}
