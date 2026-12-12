//! Organization surface (`org.slint`): connects to self-hosted `pod-org-host`
//! covering Tier 1/2 Auth (Bootstrap, Invites, Device Code, Runners, OIDC/PKCE,
//! SCIM 2.0), Rooms with real-time event streaming & emergency Stop/Resume,
//! Shared Org Agents with server-side DLP scrubber reports, Shared Artifacts,
//! Groups & Signed Ed25519 Policy Bundles, MCP Registry & Approval Cards, and
//! Immutable Hash-Chained Audit Log verification.


mod agents;
mod auth;
mod console;
#[cfg(feature = "e2e")]
pub(crate) mod check;
mod enterprise_gov;
mod governance;
mod managed_host;
mod oidc_callback;
mod rooms;

pub use managed_host::add_managed_host_from_connection;

use std::cell::RefCell;
use std::rc::Rc;

use clarp_core::host_mode::RoutingProfile;
use clarp_core::org_client::{
    self, OrgAgentTurnResult, OrgArtifactDetail, OrgArtifactSummary, OrgConfig, OrgMcpServer,
    OrgRoomMessage, OrgRoomSummary, OrgSharedAgent, OrgSignedBundle, OrgSkill, OrgUserProfile,
};
use clarp_net::org::OrgHttpClient;
use clarp_presenter::org::{
    self as org_presenter, format_role_map, format_ts_ms, parse_role_map, short_hash, split_csv,
};
use slint::{ComponentHandle, SharedString};
use tokio::task::JoinHandle;

use crate::{App, AppWindow, OrgBridge, OrgGovBridge};
use crate::launch::protocol::Link;

use self::agents::{run_refresh_agents, run_refresh_artifacts};
use self::auth::run_check_health;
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
    room_messages: Vec<OrgRoomMessage>,
    room_stream: Option<JoinHandle<()>>,
    agents: Vec<OrgSharedAgent>,
    selected_agent_id: String,
    agent_turns: Vec<OrgAgentTurnResult>,
    artifacts: Vec<OrgArtifactSummary>,
    selected_artifact: Option<OrgArtifactDetail>,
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



fn keyring_enabled() -> bool {
    std::env::var("CLARP_KEYRING").map_or(true, |v| v != "off")
}

/// Persists in-memory Org secrets (`access_token`, `refresh_token`, `scim_token`)
/// to the configured OS credential store keyed by normalized Org server URL.
pub(super) fn persist_org_secrets(app: &Rc<App>, cfg: &OrgConfig) {
    if !keyring_enabled() {
        return;
    }
    let key = org_client::org_credential_key(&cfg.effective_base_url());
    let backend = clarp_net::credentials::Backend::from_settings(app.engine.borrow().settings());
    let runtime = app.engine.borrow().runtime();
    if cfg.has_secrets() {
        let payload = cfg.encode_secrets();
        runtime.spawn(async move {
            if let Err(err) = backend.store(&key, &payload).await {
                eprintln!("clarp-slint: could not store org credentials: {err}");
            }
        });
    } else {
        runtime.spawn(async move {
            let _ = backend.remove(&key).await;
        });
    }
}

/// Removes persisted Org secrets for `base_url` from the OS credential store.
pub(super) fn remove_org_secrets(app: &Rc<App>, base_url: &str) {
    if !keyring_enabled() {
        return;
    }
    let key = org_client::org_credential_key(base_url);
    let backend = clarp_net::credentials::Backend::from_settings(app.engine.borrow().settings());
    let runtime = app.engine.borrow().runtime();
    runtime.spawn(async move {
        let _ = backend.remove(&key).await;
    });
}

fn current_client(window: &AppWindow) -> Option<(tokio::runtime::Handle, OrgHttpClient, OrgConfig)> {
    let app = crate::app()?;
    let runtime = app.engine.borrow().runtime();
    let url_input = window.global::<OrgBridge>().get_server_url().to_string();
    let (cfg, switched) = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let switched = st
            .config
            .switch_base_url(&url_input, app.engine.borrow_mut().settings_mut());
        (st.config.clone(), switched)
    });
    if switched {
        window.global::<OrgBridge>().set_scim_token(SharedString::new());
        sync_config_to_bridge(window, &cfg);
    } else if org_client::normalize_org_base_url(&url_input) == cfg.effective_base_url()
        && url_input != cfg.effective_base_url()
    {
        window.global::<OrgBridge>().set_server_url(cfg.effective_base_url().into());
    }
    let client = OrgHttpClient::from_config(&cfg);
    Some((runtime, client, cfg))
}

fn sync_config_to_bridge(window: &AppWindow, cfg: &OrgConfig) {
    console::reset(window);
    let bridge = window.global::<OrgBridge>();
    bridge.set_user_display_name("".into());
    bridge.set_user_email("".into());
    bridge.set_user_groups_label("".into());
    bridge.set_user_admin_groups_label("".into());
    bridge.set_directory_users(Default::default());
    bridge.set_scim_users(Default::default());
    bridge.set_created_runner_info("".into());
    bridge.set_device_flow_result("".into());
    let base = cfg.effective_base_url();
    if bridge.get_server_url().as_str() != base.as_str() {
        bridge.set_server_url(base.into());
    }
    bridge.set_org_name(cfg.org_name.clone().into());
    bridge.set_org_id(cfg.org_id.clone().into());
    bridge.set_signed_in(cfg.has_session());
    bridge.set_user_id(cfg.user_id.clone().into());
    bridge.set_user_role(cfg.role.clone().into());
    bridge.set_device_id(cfg.device_id.clone().into());
    sync_governance_roles(window, "", &[]);
    if cfg.scim_token.is_empty() {
        bridge.set_scim_token(SharedString::new());
    } else if bridge.get_scim_token().is_empty() {
        bridge.set_scim_token(cfg.scim_token.clone().into());
    }
}

fn apply_profile_to_bridge(window: &AppWindow, profile: &OrgUserProfile) {
    let bridge = window.global::<OrgBridge>();
    if !profile.active || bridge.get_user_id().as_str() != profile.id
        || bridge.get_user_role().as_str() != profile.role
    {
        console::reset(window);
        bridge.set_directory_users(Default::default());
    }
    bridge.set_user_id(profile.id.clone().into());
    bridge.set_user_display_name(profile.display_name.clone().into());
    bridge.set_user_email(profile.email.clone().into());
    bridge.set_user_role(profile.role.clone().into());
    bridge.set_user_groups_label(profile.groups.join(", ").into());
    bridge.set_user_admin_groups_label(profile.admin_groups.join(", ").into());
    if profile.active {
        sync_governance_roles(window, &profile.role, &profile.admin_groups);
    } else {
        sync_governance_roles(window, "", &[]);
    }
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.config.user_id = profile.id.clone();
        st.config.role = profile.role.clone();
        console::profile(window, &st.config, profile.active);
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
        if console::is_tab(&tab_str) {
            if !window.global::<crate::OrgConsole>().get_allowed() {
                return;
            }
            window.global::<OrgBridge>().invoke_dismiss_banner();
        }
        if tab_str != "rooms" {
            stop_room_stream();
        }
        window.global::<OrgBridge>().set_active_tab(tab);
        console::select(&window);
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
    console::wire(window);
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
        "members" | "budgets" => console::select(window),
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
    open_surface(app, window, false);
}

pub(crate) fn open_link(app: &Rc<App>, window: &AppWindow, link: Link<'_>) {
    // A repeated launch must not reset the epoch of a pending sign-in.
    if window.global::<OrgGovBridge>().get_managed_host_busy() {
        return;
    }
    stop_room_stream();
    let bridge = window.global::<OrgBridge>();
    bridge.set_active_tab("connect".into());
    if let Link::Join(raw) = link {
        bridge.set_join_input(raw.into());
    }
    open_surface(app, window, matches!(link, Link::SignIn));
}

// Loading saved credentials resets the authorization epoch. Start SSO only
// after that read, so a previous session cannot invalidate its own renewal.
fn finish_open(window: &AppWindow, sign_in: bool) {
    let base = STATE.with_borrow(|state| state.config.base_url.clone());
    if sign_in {
        if base.starts_with("https://") {
            managed_host::run_oidc_login(window, base, true);
        } else {
            set_error(window, "Configure your organization HTTPS address before starting SSO.");
        }
    } else if !base.trim().is_empty() {
        run_check_health(window);
    }
}

fn open_surface(app: &Rc<App>, window: &AppWindow, sign_in: bool) {
    window.set_surface("organization".into());
    crate::updates_view::clear_if_hidden(window);
    crate::artifacts_library_view::clear_if_hidden(window);
    crate::teams_view::clear_if_hidden(window);
    crate::intentions_view::clear_if_hidden(window);
    crate::dashboards_view::clear_if_hidden(window);

    let cfg = {
        let engine = app.engine.borrow();
        OrgConfig::load(engine.settings())
    };
    let had_legacy_plaintext = cfg.has_secrets();
    // Reopening with keyring disabled must keep the authenticated in-memory account.
    let cfg = STATE.with_borrow(|s| {
        if !keyring_enabled() && !had_legacy_plaintext && cfg.user_id == s.config.user_id
            && cfg.effective_base_url() == s.config.effective_base_url() && s.config.has_session()
        {
            s.config.clone()
        } else {
            cfg
        }
    });
    if had_legacy_plaintext {
        // Migrate legacy plaintext tokens out of settings.json into the credential store.
        cfg.save(app.engine.borrow_mut().settings_mut());
        persist_org_secrets(app, &cfg);
    }
    STATE.with(|s| {
        s.borrow_mut().config = cfg.clone();
    });
    sync_config_to_bridge(window, &cfg);
    if !had_legacy_plaintext && keyring_enabled() && !cfg.base_url.trim().is_empty() {
        let generation = console::epoch();
        let base_expected = cfg.effective_base_url();
        let key = org_client::org_credential_key(&base_expected);
        let backend = clarp_net::credentials::Backend::from_settings(app.engine.borrow().settings());
        let runtime = app.engine.borrow().runtime();
        runtime.spawn(async move {
            let raw = backend.lookup(&key).await;
            let _ = slint::invoke_from_event_loop(move || {
                let Some(window) = crate::window() else { return };
                if console::epoch() != generation { return; }
                if !raw.trim().is_empty() {
                    STATE.with(|s| {
                        let mut st = s.borrow_mut();
                        if st.config.effective_base_url() == base_expected
                            && st.config.apply_secrets_json(&raw)
                        {
                            sync_config_to_bridge(&window, &st.config);
                        }
                    });
                }
                finish_open(&window, sign_in);
            });
        });
    } else {
        finish_open(window, sign_in);
    }
    crate::motion::sync(app, window);
    window.invoke_focus_organization();
}
