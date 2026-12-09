//! Organization surface (`org.slint`): connects to self-hosted `pod-org-host`
//! covering Tier 1/2 Auth (Bootstrap, Invites, Device Code, Runners, OIDC/PKCE,
//! SCIM 2.0), Rooms with real-time event streaming & emergency Stop/Resume,
//! Shared Org Agents with server-side DLP scrubber reports, Shared Artifacts,
//! Groups & Signed Ed25519 Policy Bundles, MCP Registry & Approval Cards, and
//! Immutable Hash-Chained Audit Log verification.


mod agents;
mod auth;
mod governance;
mod rooms;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use chrono::{Local, TimeZone};
use clarp_core::org_client::{
    self, OrgAgentTurnResult, OrgArtifactDetail, OrgArtifactSummary, OrgConfig, OrgRoomMessage,
    OrgRoomSummary, OrgSharedAgent, OrgSignedBundle, OrgUserProfile,
};
use clarp_net::org::OrgHttpClient;
use slint::{ComponentHandle, SharedString};
use tokio::task::JoinHandle;

use crate::{App, AppWindow, OrgBridge};

use self::agents::{run_refresh_agents, run_refresh_artifacts};
use self::auth::run_check_health;
use self::governance::{run_refresh_audit, run_refresh_mcp, run_refresh_policies};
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
}

thread_local! {
    static STATE: RefCell<OrgState> = RefCell::new(OrgState::default());
}

fn split_csv(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_role_map(raw: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for entry in raw.split(',') {
        if let Some((k, v)) = entry.split_once('=') {
            let k = k.trim();
            let v = v.trim();
            if !k.is_empty() && !v.is_empty() {
                map.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    map
}

fn format_role_map(map: &BTreeMap<String, String>) -> String {
    map.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn short_hash(hash: &str) -> String {
    if hash.len() <= 12 {
        hash.to_owned()
    } else {
        hash[..12].to_owned()
    }
}

fn format_ts_ms(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    match Local.timestamp_millis_opt(ts_ms).single() {
        Some(dt) => dt.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => ts_ms.to_string(),
    }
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
    let url_input = window.global::<OrgBridge>().get_server_url().to_string();
    let cfg = STATE.with(|s| {
        let mut st = s.borrow_mut();
        let norm = org_client::normalize_org_base_url(&url_input);
        if !norm.is_empty() && st.config.base_url != norm {
            st.config.base_url = norm;
            st.config.save(app.engine.borrow_mut().settings_mut());
        }
        st.config.clone()
    });
    let client = OrgHttpClient::from_config(&cfg);
    Some((runtime, client, cfg))
}

fn sync_config_to_bridge(window: &AppWindow, cfg: &OrgConfig) {
    let bridge = window.global::<OrgBridge>();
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
    if !cfg.scim_token.is_empty() && bridge.get_scim_token().is_empty() {
        bridge.set_scim_token(cfg.scim_token.clone().into());
    }
}

fn apply_profile_to_bridge(window: &AppWindow, profile: &OrgUserProfile) {
    let bridge = window.global::<OrgBridge>();
    bridge.set_user_id(profile.id.clone().into());
    bridge.set_user_display_name(profile.display_name.clone().into());
    bridge.set_user_email(profile.email.clone().into());
    bridge.set_user_role(profile.role.clone().into());
    bridge.set_user_groups_label(profile.groups.join(", ").into());
    bridge.set_user_admin_groups_label(profile.admin_groups.join(", ").into());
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
    let bridge = window.global::<OrgBridge>();
    bridge.set_bundle_revision(bundle.revision.to_string().into());
    bridge.set_bundle_classification(bundle.effective_classification.clone().into());
    bridge.set_bundle_local_stt(
        if bundle.require_local_stt {
            "Local STT required"
        } else {
            "Local STT optional"
        }
        .into(),
    );
    bridge.set_bundle_signature(bundle.signature.clone().into());
    bridge.set_bundle_etag(bundle.etag.clone().unwrap_or_default().into());
    let summary = format!(
        "Org rules: {} · Group rules: {} · Denied tools: {} · Denied domains: {} · Skills: {} · MCP servers: {}",
        bundle.org_rules.len(),
        bundle.group_rules.len(),
        if bundle.denied_tools.is_empty() {
            "none".to_owned()
        } else {
            bundle.denied_tools.join(", ")
        },
        if bundle.denied_domains.is_empty() {
            "none".to_owned()
        } else {
            bundle.denied_domains.join(", ")
        },
        bundle.skills.len(),
        bundle.mcp_servers.len(),
    );
    bridge.set_bundle_summary(summary.into());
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
            "mcp" => run_refresh_mcp(&window),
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
        "mcp" => run_refresh_mcp(window),
        "audit" => run_refresh_audit(window),
        _ => run_check_health(window),
    }
}

/// Opens the Organization surface, loading persisted `OrgConfig` from Settings.
pub fn open(app: &Rc<App>, window: &AppWindow) {
    window.set_surface("organization".into());
    crate::updates_view::clear_if_hidden(window);
    crate::teams_view::clear_if_hidden(window);
    crate::intentions_view::clear_if_hidden(window);
    crate::dashboards_view::clear_if_hidden(window);

    let cfg = {
        let engine = app.engine.borrow();
        OrgConfig::load(engine.settings())
    };
    STATE.with(|s| {
        s.borrow_mut().config = cfg.clone();
    });
    sync_config_to_bridge(window, &cfg);
    if !cfg.base_url.trim().is_empty() {
        run_check_health(window);
    }
    crate::motion::sync(app, window);
    window.invoke_focus_organization();
}
