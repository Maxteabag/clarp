//! Real sign-in callbacks against a loopback fixture. Replies wait for the
//! user to sign out, so the result does not depend on scheduling the network.
use std::path::PathBuf;
use std::time::Duration;

use slint::ComponentHandle;

use super::{Stage, check, run_stages, shot};
use crate::{OrgBridge, OrgGovBridge};

fn marker(name: &str) -> PathBuf {
    let root = std::env::var_os("CLARP_TEST_ORG").expect("run via tests/check.sh");
    PathBuf::from(root).join(name)
}

fn signal(name: &str) {
    std::fs::write(marker(name), "").unwrap();
}

fn start_join(window: &crate::AppWindow) {
    let bridge = window.global::<OrgBridge>();
    let server = std::fs::read_to_string(marker("base")).unwrap();
    bridge.set_join_input(format!("clarp://org-join?code=example&url={server}").into());
    bridge.invoke_submit_join();
}

fn signed_out(window: &crate::AppWindow) {
    let bridge = window.global::<OrgBridge>();
    let gov = window.global::<OrgGovBridge>();
    check(!bridge.get_signed_in(), "late response cannot sign the desktop back in");
    check(bridge.get_user_id().is_empty() && bridge.get_device_id().is_empty(), "identity stays cleared");
    check(bridge.get_user_email().is_empty() && bridge.get_user_display_name().is_empty()
        && bridge.get_user_groups_label().is_empty(), "the previous profile is gone");
    check(!gov.get_is_org_admin() && !gov.get_is_governance_admin(), "admin controls stay unavailable");
    check(bridge.get_created_runner_info().is_empty() && bridge.get_selected_artifact_content().is_empty(),
        "no enrollment result or artifact survives sign-out");
}

pub fn session_check(out: String) {
    let before = out.clone();
    let stages: Vec<Stage> = vec![
        ("organization", Box::new(|_, window, _| {
            crate::org_view::open(&super::app_now(), window);
            true
        })),
        ("accept invite", Box::new(move |_, window, _| {
            shot(&before, "01-organization");
            start_join(window);
            true
        })),
        ("joined", Box::new(move |_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if !bridge.get_server_healthy() || !bridge.get_signed_in() || bridge.get_busy() {
                return false;
            }
            check(bridge.get_user_id() == "test-owner", "legacy link reached the intended organization");
            check(window.global::<OrgGovBridge>().get_is_org_admin(), "owner sees admin controls");
            shot(&out, "02-signed-in");
            // Sample bridge content left by admin and artifact actions.
            bridge.set_created_runner_info("example enrollment".into());
            bridge.set_selected_artifact_content("draft".into());
            bridge.invoke_refresh_token();
            true
        })),
        ("sign out during rotation", Box::new(|_, window, _| {
            if !marker("refresh-requested").exists() { return false; }
            window.global::<OrgBridge>().invoke_sign_out();
            signed_out(window);
            signal("send-refresh");
            true
        })),
        ("late rotation", Box::new(|_, window, elapsed| {
            if !marker("refresh-sent").exists() || elapsed < Duration::from_millis(500) { return false; }
            signed_out(window);
            signal("hold-profile");
            start_join(window);
            true
        })),
        ("sign out during profile read", Box::new(|_, window, _| {
            if !marker("profile-requested").exists() { return false; }
            window.global::<OrgBridge>().invoke_sign_out();
            signal("send-profile");
            true
        })),
        ("late profile", Box::new(|_, window, elapsed| {
            if !marker("profile-sent").exists() || elapsed < Duration::from_millis(500) { return false; }
            signed_out(window);
            true
        })),
    ];
    run_stages(stages);
}

pub fn storage_check() {
    let stages: Vec<Stage> = vec![
        ("owner", Box::new(|_, window, _| {
            crate::org_view::open(&super::app_now(), window);
            start_join(window);
            true
        })),
        ("sign out during store", Box::new(|_, window, _| {
            if !marker("store-started").exists() { return false; }
            window.global::<OrgBridge>().invoke_sign_out();
            true
        })),
        ("release write", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_millis(450) { return false; }
            signal("finish-store");
            true
        })),
        ("credentials removed", Box::new(|_, window, _| {
            if !marker("store-finished").exists() || !marker("remove-finished").exists() {
                return false;
            }
            check(!marker("present").exists(), "sign-out removal follows a slow credential write");
            signal("old-lookup");
            crate::org_view::open(&super::app_now(), window);
            true
        })),
        ("new login while restoring", Box::new(|_, window, _| {
            if !marker("lookup-started").exists() { return false; }
            start_join(window);
            true
        })),
        ("new profile", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if !bridge.get_signed_in() || bridge.get_busy() { return false; }
            check(bridge.get_user_id() == "test-owner", "the new session has its own identity");
            signal("finish-lookup");
            true
        })),
        ("old credentials arrive", Box::new(|_, window, elapsed| {
            if !marker("lookup-finished").exists() || elapsed < Duration::from_millis(700) {
                return false;
            }
            check(window.global::<OrgBridge>().get_user_id() == "test-owner",
                "a lookup that predates a login cannot overwrite the new credentials");
            true
        })),
    ];
    run_stages(stages);
}

pub fn selection_check() {
    use slint::Model;
    let stages: Vec<Stage> = vec![
        ("owner", Box::new(|_, window, _| {
            crate::org_view::open(&super::app_now(), window);
            start_join(window);
            true
        })),
        ("invite", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if !bridge.get_signed_in() || bridge.get_busy() { return false; }
            bridge.set_invite_email("next@example.org".into());
            bridge.set_invite_name("Next member".into());
            bridge.invoke_submit_create_invite();
            true
        })),
        ("share invite", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if bridge.get_created_invite_url().is_empty() { return false; }
            let entry = clarp_core::org_client::parse_org_join_link(&bridge.get_created_invite_url());
            let base = std::fs::read_to_string(marker("base")).unwrap();
            check(entry.server_url.as_deref() == Some(base.trim()), "a new member receives the sign-in address with the invitation");
            check(entry.org_id.as_deref() == Some("example") && entry.code == "sample", "the invitation still selects the intended organization and code");
            true
        })),
        ("load agents", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if !bridge.get_signed_in() || bridge.get_busy() { return false; }
            bridge.invoke_select_tab("agents".into());
            true
        })),
        ("send", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if bridge.get_selected_agent_id() != "a" { return false; }
            bridge.set_agent_turn_body("example".into());
            bridge.invoke_send_agent_turn();
            true
        })),
        ("switch agent", Box::new(|_, window, _| {
            if !marker("turn-requested").exists() { return false; }
            let bridge = window.global::<OrgBridge>();
            bridge.set_agent_turn_body("draft for a".into());
            bridge.invoke_select_agent("b".into());
            check(bridge.get_agent_turn_body().is_empty(), "a draft cannot follow a different recipient");
            signal("send-turn");
            true
        })),
        ("different recipient", Box::new(|_, window, elapsed| {
            if !marker("turn-sent").exists() || elapsed < Duration::from_millis(500) { return false; }
            let bridge = window.global::<OrgBridge>();
            check(bridge.get_selected_agent_id() == "b" && bridge.get_agent_turns().row_count() == 0,
                "late acknowledgement stays out of another agent's conversation");
            bridge.invoke_select_agent("a".into());
            check(bridge.get_agent_turn_body() == "draft for a", "returning to the original agent restores the draft");
            bridge.set_agents_group_filter("other".into());
            bridge.invoke_refresh_agents();
            true
        })),
        ("filter changed", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if bridge.get_shared_agents().row_count() != 1 { return false; }
            check(bridge.get_selected_agent_id() == "c" && bridge.get_agent_turns().row_count() == 0,
                "selection follows visible membership when the group changes");
            bridge.invoke_select_artifact("first".into());
            true
        })),
        ("second artifact", Box::new(|_, window, _| {
            if !marker("first-requested").exists() { return false; }
            window.global::<OrgBridge>().invoke_select_artifact("second".into());
            true
        })),
        ("return older detail", Box::new(|_, window, _| {
            if window.global::<OrgBridge>().get_selected_artifact_id() != "second" { return false; }
            signal("send-first");
            true
        })),
        ("latest detail wins", Box::new(|_, window, elapsed| {
            if !marker("first-sent").exists() || elapsed < Duration::from_millis(500) { return false; }
            let bridge = window.global::<OrgBridge>();
            check(bridge.get_selected_artifact_id() == "second"
                && bridge.get_selected_artifact_content() == "latest", "older detail cannot replace a newer selection");
            true
        })),
    ];
    run_stages(stages);
}

fn opened(attempt: usize) -> bool {
    let log = std::env::var_os("CLARP_TEST_OPEN_URL").unwrap();
    let wanted = format!("https://signin.example.org/{attempt}");
    std::fs::read_to_string(log).unwrap_or_default().lines().any(|url| url == wanted)
}

fn action(label: &str) {
    let button = super::labelled(label);
    check(button.is_some(), &format!("visible button: {label}"));
    if let Some((x, y, w, h)) = button {
        crate::headless::click(x + w / 2., y + h / 2.);
    }
}

pub fn sso_check(out: String) {
    let first = out.clone();
    let stages: Vec<Stage> = vec![
        ("organization", Box::new(|_, window, _| {
            crate::org_view::open(&super::app_now(), window);
            window.global::<OrgBridge>().set_server_url(std::fs::read_to_string(marker("base")).unwrap().into());
            true
        })),
        ("SSO available", Box::new(move |_, _, _| {
            check(super::labelled("Bootstrap Owner").is_none(), "administrator setup is collapsed on first use");
            check(super::labelled("Organization domain").is_some_and(|(_, _, _, h)| h > 0. && h <= 38.),
                "work address has single-line height");
            shot(&first, "01-sso");
            action("Sign in with SSO");
            true
        })),
        ("cancel", Box::new(move |_, window, _| {
            if !opened(1) { return false; }
            let gov = window.global::<OrgGovBridge>();
            check(gov.get_managed_host_busy(), "one pending sign-in owns the browser callback");
            check(super::labelled("Organization domain").is_some_and(|(_, _, _, h)| h > 0. && h <= 38.),
                "waiting for a browser does not stretch the address field");
            shot(&out, "02-browser");
            action("Cancel");
            true
        })),
        ("late browser", Box::new(|_, window, _| {
            if window.global::<OrgGovBridge>().get_managed_host_busy() { return false; }
            signal("return-1");
            true
        })),
        ("retry", Box::new(|_, _, _| {
            if !marker("cancelled").exists() { return false; }
            check(!marker("exchanged").exists(), "cancel closes the real listener without exchanging a code");
            action("Sign in with SSO");
            true
        })),
        ("browser returns", Box::new(|_, _, _| {
            if !opened(2) { return false; }
            signal("return-2");
            true
        })),
        ("organization only", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if !bridge.get_signed_in() || window.global::<OrgGovBridge>().get_managed_host_busy() {
                return false;
            }
            check(marker("returned-2").exists(), "stale state ignored and PKCE verified");
            check(!marker("assigned").exists() && window.get_surface() == "organization",
                "organization-only SSO does not change the connected Host");
            bridge.invoke_sign_out();
            crate::org_view::open(&super::app_now(), window);
            true
        })),
        ("managed login", Box::new(|_, window, _| {
            let server = std::fs::read_to_string(marker("base")).unwrap();
            window.global::<OrgBridge>().set_server_url(server.clone().into());
            if window.global::<OrgBridge>().get_busy() { return false; }
            action("Add Managed Host");
            true
        })),
        ("managed browser return", Box::new(|_, _, _| {
            if !opened(3) { return false; }
            signal("return-3");
            true
        })),
        ("provisioned", Box::new(|_, window, _| {
            if window.get_surface() != "chats" || !marker("returned-3").exists() { return false; }
            let exchanges = std::fs::read_to_string(marker("exchanged")).unwrap_or_default();
            check(exchanges.lines().collect::<Vec<_>>() == ["test-2", "test-3"], "one code exchange for each completed login");
            check(std::fs::read_to_string(marker("assigned")).unwrap_or_default() == "assigned\n",
                "only the managed choice requested an assigned Host, exactly once");
            check(window.global::<OrgGovBridge>().get_managed_host_status().contains("Project Host"),
                "the fixture's assignment reaches the desktop connection flow");
            true
        })),
    ];
    run_stages(stages);
}

/// A room has no history. Its first message arrives while the stream is
/// opening. A second member then pauses and resumes the room.
pub fn rooms_check() {
    use slint::Model;
    let stages: Vec<Stage> = vec![
        ("join", Box::new(|_, window, _| {
            crate::org_view::open(&super::app_now(), window);
            start_join(window);
            true
        })),
        ("rooms tab", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if !bridge.get_signed_in() || bridge.get_busy() { return false; }
            bridge.invoke_select_tab("rooms".into());
            true
        })),
        ("first arrival", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if bridge.get_room_messages().row_count() != 1 { return false; }
            check(bridge.get_room_stream_live(), "the selected room is connected");
            check(marker("empty-cursor").exists(), "an empty history subscribes at zero");
            check(marker("state-requested").exists(), "the desktop opts in to room state updates");
            check(!bridge.get_selected_room_stopped(), "the initial active state keeps posting available");
            check(!bridge.get_status_message().contains("halted"), "a snapshot is silent");
            // Peer updates must not complete a pending action or clear its error.
            bridge.set_busy(true);
            bridge.set_error_message("Unrelated result".into());
            signal("pause-room");
            true
        })),
        ("paused", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if !bridge.get_selected_room_stopped() || !bridge.get_status_message().contains("halted") {
                return false;
            }
            check(bridge.get_busy() && bridge.get_error_message() == "Unrelated result",
                "a peer pausing the room leaves unrelated work alone");
            signal("resume-room");
            true
        })),
        ("resumed", Box::new(|_, window, _| {
            let bridge = window.global::<OrgBridge>();
            if bridge.get_room_messages().row_count() != 2 { return false; }
            check(!bridge.get_selected_room_stopped(), "a peer resuming the room restores posting");
            check(bridge.get_status_message().contains("resumed"), "the status no longer claims the room is paused");
            check(bridge.get_busy() && bridge.get_error_message() == "Unrelated result",
                "a peer resuming the room leaves unrelated work alone");
            signal("room-checked");
            true
        })),
    ];
    run_stages(stages);
}
