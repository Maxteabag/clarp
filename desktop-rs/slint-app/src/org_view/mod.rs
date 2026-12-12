//! Organization surface (`org.slint`): connects to self-hosted `pod-org-host`
//! covering Tier 1/2 Auth (Bootstrap, Invites, Device Code, Runners, OIDC/PKCE,
//! SCIM 2.0), Rooms with real-time event streaming & emergency Stop/Resume,
//! Shared Org Agents with server-side DLP scrubber reports, Shared Artifacts,
//! Groups & Signed Ed25519 Policy Bundles, MCP Registry & Approval Cards, and
//! Immutable Hash-Chained Audit Log verification.


mod agents;
mod auth;
mod credentials;
mod session;
mod enterprise_gov;
mod governance;
mod managed_host;
mod rooms;

pub use managed_host::{add_managed_host_from_connection, cancel_managed_login};

use std::cell::RefCell;
use std::rc::Rc;

use clarp_core::host_mode::RoutingProfile;
use clarp_core::org_client::{
    OrgAgentTurnResult, OrgArtifactDetail, OrgArtifactSummary, OrgConfig, OrgMcpServer,
    OrgRoomMessage, OrgRoomSummary, OrgSharedAgent, OrgSignedBundle, OrgSkill, OrgUserProfile,
};
use clarp_net::org::OrgHttpClient;
use clarp_presenter::org::{
    self as org_presenter, format_role_map, format_ts_ms, parse_role_map, short_hash, split_csv,
};
use slint::{ComponentHandle, SharedString};
use tokio::task::JoinHandle;

use crate::{App, AppWindow, OrgBridge, OrgGovBridge};

use self::agents::{run_refresh_agents, run_refresh_artifacts};
use self::auth::run_check_health;
use self::credentials::{persist_org_secrets, remove_org_secrets};
use self::enterprise_gov::{
    run_load_routing, run_refresh_gov_mcp, run_refresh_gov_skills, run_refresh_managed_hosts,
    sync_governance_roles,
};
use self::governance::{run_refresh_audit, run_refresh_policies};
use self::rooms::{run_refresh_rooms, stop_room_stream};

#[derive(Default)]
struct OrgState {
    config: OrgConfig,
    rooms: Vec<OrgRoomSummary>,
    selected_room_id: String,
    resume_room_id: String,
    room_visit: u64,
    room_messages: Vec<OrgRoomMessage>,
    room_stream: Option<JoinHandle<()>>,
    managed_login: Option<(uuid::Uuid, JoinHandle<()>)>,
    agents: Vec<OrgSharedAgent>,
    selected_agent_id: String,
    agent_turns: Vec<OrgAgentTurnResult>,
    agent_drafts: std::collections::BTreeMap<String, String>,
    agent_list_request: u64,
    artifact_request: u64,
    artifacts: Vec<OrgArtifactSummary>,
    selected_artifact: Option<OrgArtifactDetail>,
    profile_read: u64,
    bundle_read: u64,
    bundle_etag: Option<String>,
    gov_skills: Vec<OrgSkill>,
    gov_mcp_servers: Vec<OrgMcpServer>,
    routing_profiles: Vec<RoutingProfile>,
}

thread_local! {
    static STATE: RefCell<OrgState> = RefCell::new(OrgState::default());
}

fn set_busy(window: &AppWindow, busy: bool) {
    window.global::<OrgBridge>().set_busy(busy);
}

fn set_error(window: &AppWindow, msg: impl Into<String>) {
    let bridge = window.global::<OrgBridge>();
    bridge.set_busy(false);
    bridge.set_error_message(msg.into().into());
}

fn set_status(window: &AppWindow, msg: impl Into<String>) {
    let bridge = window.global::<OrgBridge>();
    bridge.set_busy(false);
    bridge.set_error_message(SharedString::new());
    bridge.set_status_message(msg.into().into());
}

fn current_client(window: &AppWindow) -> Option<(tokio::runtime::Handle, OrgHttpClient, OrgConfig)> {
    let app = crate::app()?;
    let runtime = app.engine.borrow().runtime();
    let url_input = clarp_core::org_client::normalize_org_domain_or_url(
        &window.global::<OrgBridge>().get_server_url(),
    );
    if url_input.is_empty() {
        // i18n: Organization server tools, invalid address.
        set_error(window, clarp_core::tr!("Enter your organization domain or URL."));
        return None;
    }
    let (cfg, switched, previous) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let previous = !st.config.base_url.is_empty() || st.config.has_secrets();
        let switched = st
            .config
            .switch_base_url(&url_input, app.engine.borrow_mut().settings_mut());
        (st.config.clone(), switched, previous)
    });
    if switched {
        if previous {
            session::reset(window);
        } else {
            cancel_managed_login(window);
        }
        sync_config_to_bridge(window, &cfg);
    }
    let client = OrgHttpClient::from_config(&cfg);
    Some((runtime, client, cfg))
}

fn sync_config_to_bridge(window: &AppWindow, cfg: &OrgConfig) {
    let bridge = window.global::<OrgBridge>();
    let base = cfg.base_url.clone();
    if bridge.get_server_url().as_str() != base.as_str() {
        bridge.set_server_url(base.into());
    }
    bridge.set_org_name(cfg.org_name.clone().into());
    bridge.set_org_id(cfg.org_id.clone().into());
    bridge.set_signed_in(cfg.has_session());
    // A saved role alone is not evidence that restoration succeeded.
    let (user, role, device) = if cfg.has_session() {
        (cfg.user_id.as_str(), cfg.role.as_str(), cfg.device_id.as_str())
    } else {
        ("", "", "")
    };
    bridge.set_user_id(user.into());
    bridge.set_user_role(role.into());
    bridge.set_device_id(device.into());
    sync_governance_roles(window, role, &[]);
    if cfg.scim_token.is_empty() {
        bridge.set_scim_token(SharedString::new());
    } else if bridge.get_scim_token().is_empty() {
        bridge.set_scim_token(cfg.scim_token.clone().into());
    }
}

fn apply_profile_to_bridge(window: &AppWindow, profile: &OrgUserProfile) {
    if profile.role == "external_guest" {
        session::clear_member_data(window);
    }
    let bridge = window.global::<OrgBridge>();
    bridge.set_user_id(profile.id.clone().into());
    bridge.set_user_display_name(profile.display_name.clone().into());
    bridge.set_user_email(profile.email.clone().into());
    bridge.set_user_role(profile.role.clone().into());
    bridge.set_user_groups_label(profile.groups.join(", ").into());
    bridge.set_user_admin_groups_label(profile.admin_groups.join(", ").into());
    sync_governance_roles(window, &profile.role, &profile.admin_groups);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.config.user_id = profile.id.clone();
        st.config.role = profile.role.clone();
        if let Some(app) = crate::app() {
            st.config.save(app.engine.borrow_mut().settings_mut());
        }
    });
}

fn apply_bundle_to_bridge(window: &AppWindow, bundle: &OrgSignedBundle) {
    let vm = org_presenter::project_bundle(bundle);
    let bridge = window.global::<OrgBridge>();
    bridge.set_bundle_revision(vm.revision.into());
    bridge.set_bundle_classification(vm.classification.into());
    bridge.set_bundle_local_stt(vm.local_stt_label.into());
    bridge.set_bundle_signature(vm.signature.into());
    bridge.set_bundle_etag(vm.etag.into());
    bridge.set_bundle_summary(vm.summary.into());
}


/// Wires all `OrgBridge` callbacks once at startup.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<OrgBridge>();
    bridge.on_link_clicked(|url| crate::open_link(&url));

    bridge.on_select_tab(|tab| {
        let Some(window) = crate::window() else { return };
        let tab_str = tab.to_string();
        if tab_str != "rooms" {
            stop_room_stream();
        }
        window.global::<OrgBridge>().set_active_tab(tab);
        let signed_in = STATE.with(|s| s.borrow().config.has_session());
        if !signed_in {
            return;
        }
        match tab_str.as_str() {
            "connect" => run_check_health(&window),
            "rooms" => run_refresh_rooms(&window),
            "agents" => run_refresh_agents(&window),
            "artifacts" => run_refresh_artifacts(&window),
            "policies" => run_refresh_policies(&window),
            "skills" => run_refresh_gov_skills(&window),
            "mcp" => run_refresh_gov_mcp(&window),
            "routing" => run_load_routing(&window),
            "managed-hosts" => run_refresh_managed_hosts(&window),
            "audit" => run_refresh_audit(&window),
            _ => {}
        }
    });

    bridge.on_dismiss_banner(|| {
        if let Some(window) = crate::window() {
            let b = window.global::<OrgBridge>();
            b.set_error_message(SharedString::new());
            b.set_status_message(SharedString::new());
        }
    });


    auth::wire(&bridge);
    rooms::wire(&bridge);
    agents::wire(&bridge);
    governance::wire(&bridge);
    let gov = window.global::<OrgGovBridge>();
    managed_host::wire(&gov);
    enterprise_gov::wire(&gov);
}

/// Stops background room streaming when leaving the Organization surface.
pub fn clear_if_hidden(window: &AppWindow) {
    if window.get_surface() == "organization" {
        return;
    }
    stop_room_stream();
}

/// Refreshes whichever Organization sub-tab is currently visible (`F5`).
pub fn refresh_active(window: &AppWindow) {
    if window.get_surface() != "organization" {
        return;
    }
    match window.global::<OrgBridge>().get_active_tab().as_str() {
        "rooms" => run_refresh_rooms(window),
        "agents" => run_refresh_agents(window),
        "artifacts" => run_refresh_artifacts(window),
        "policies" => run_refresh_policies(window),
        "skills" => run_refresh_gov_skills(window),
        "mcp" => run_refresh_gov_mcp(window),
        "routing" => run_load_routing(window),
        "managed-hosts" => run_refresh_managed_hosts(window),
        "audit" => run_refresh_audit(window),
        _ => run_check_health(window),
    }
}

/// Opens the Organization surface, loading persisted `OrgConfig` from Settings.
pub fn open(app: &Rc<App>, window: &AppWindow) {
    show_workspace(app, window, WorkspaceEntry::Restore);
}

enum WorkspaceEntry {
    Restore,
    // save_auth_session already applied the profile and started its refresh.
    FreshLogin,
}

fn show_workspace(app: &Rc<App>, window: &AppWindow, entry: WorkspaceEntry) {
    window.set_surface("organization".into());
    crate::updates_view::clear_if_hidden(window);
    crate::artifacts_library_view::clear_if_hidden(window);
    crate::teams_view::clear_if_hidden(window);
    crate::intentions_view::clear_if_hidden(window);
    crate::dashboards_view::clear_if_hidden(window);

    if matches!(entry, WorkspaceEntry::Restore) {
        restore_account(app, window);
    }
    crate::motion::sync(app, window);
    window.invoke_focus_organization();
}

fn restore_account(app: &Rc<App>, window: &AppWindow) {
    let saved = OrgConfig::load(app.engine.borrow().settings());
    // In-memory credentials are newer than a pending keyring write. They
    // are also the only copy when the user chose to turn off the keyring.
    let active = STATE.with(|s| s.borrow().config.clone());
    let matches = active.effective_base_url() == saved.effective_base_url();
    if !matches && !active.base_url.is_empty() {
        session::reset(window);
    }
    let cfg = if saved.has_secrets() {
        // Migrate legacy plaintext tokens out of settings.json.
        saved.save(app.engine.borrow_mut().settings_mut());
        persist_org_secrets(app, &saved);
        saved
    } else if matches && active.has_secrets() && saved.user_id == active.user_id {
        active
    } else {
        saved
    };
    STATE.with(|s| s.borrow_mut().config = cfg.clone());
    sync_config_to_bridge(window, &cfg);
    if !cfg.base_url.trim().is_empty() {
        if !cfg.has_secrets() && credentials::enabled() {
            credentials::restore(app, cfg.effective_base_url());
        } else {
            run_check_health(window);
        }
    }
}
