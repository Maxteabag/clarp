//! slint-app/tests/check.sh tiers. Real software-rendered controls, synthetic
//! loopback Host. Only its snapshot can confirm that a selection took effect.
use std::time::Duration;

use super::{
    Stage, app_now, check, check_window_size_free, element, headless, posts, press, run_stages,
    shot, view,
};
use crate::{LaunchHub, MentionBridge, ProfileBridge};
use serde_json::json;
use slint::{ComponentHandle, Model};

fn pill() -> String {
    format!("composer-model:{}", app_now().active_id())
}

fn label(id: &str) -> String {
    element(id)
        .and_then(|e| e.accessible_label())
        .map(|v| v.to_string())
        .unwrap_or_default()
}

fn check_chat(expected: &str) {
    let pane = view();
    check(
        pane.model == expected
            && pane.tiered
            && pane.backend.is_empty()
            && pane.effort.is_empty()
            && pane.default_effort.is_empty(),
        &format!("pane projects only {expected}"),
    );
    let header = label(&format!("pane-subtitle:{}", app_now().active_id()));
    check(
        header == expected,
        &format!("header shows only the tier: {header:?}"),
    );
    let row = label("row-tier:rachel");
    check(
        row == expected,
        &format!("session row shows the tier: {row:?}"),
    );
    let composer = label(&pill());
    check(
        composer == expected,
        &format!("composer pill shows only the tier: {composer:?}"),
    );
}

fn sent(count: usize, model: &str, effort: &str) -> bool {
    let calls = posts("/agent-llm");
    if calls.len() < count {
        return false;
    }
    check(
        calls.len() == count
            && calls[count - 1]["body"]
                == json!({"session":"rachel","model":model,"effort":effort}),
        &format!("request {count} carries the profile id {model} and effort {effort:?} once"),
    );
    true
}

pub(super) fn run(out: String) {
    let (initial, choices, enabled, profile) = (out.clone(), out.clone(), out.clone(), out.clone());
    let stages: Vec<Stage> = vec![
        (
            "managed chat",
            Box::new(move |app, window, elapsed| {
                if !app.engine.borrow().model_catalog_loaded()
                    || view().session != "rachel"
                    || elapsed < Duration::from_millis(500)
                {
                    return false;
                }
                check_window_size_free(window, "managed chat");
                check_chat("Atelier bleu");
                check(
                    // i18n: Chats, expected fallback tier name when a selected tier was retired.
                    label("row-tier:mike") == clarp_core::tr!("Tier").as_str(),
                    "legacy unknown tier has a neutral localized label",
                );
                let retired = window.get_chats().iter().find(|chat| chat.session == "mike");
                check(
                    retired.is_some_and(|chat| chat.preview == "Working"),
                    "session row retains status without legacy service or raw model metadata",
                );
                shot(&initial, "tiers-01-chat");
                check(press(&pill()), "open the rendered composer tier picker");
                true
            }),
        ),
        (
            "tier choices",
            Box::new(move |_, window, elapsed| {
                if elapsed < Duration::from_millis(250) {
                    return false;
                }
                let bridge = window.global::<MentionBridge>();
                let labels: Vec<_> = bridge
                    .get_model_labels()
                    .iter()
                    .map(|s| s.to_string())
                    .collect();
                check(
                    bridge.get_managed_mode()
                        && !bridge.get_can_switch_backend()
                        && bridge.get_backend_labels().row_count() == 0,
                    "no service controls",
                );
                check(
                    labels == ["Atelier", "Nordlys", "Côte sud"] && bridge.get_model_index() == 0,
                    &format!("arbitrary tier labels with no raw ids or descriptions: {labels:?}"),
                );
                check(
                    bridge.get_effort_labels().row_count() == 0,
                    "no effort without explicit support",
                );
                shot(&choices, "tiers-02-picker");
                check(
                    press("composer-model-choice:1"),
                    "select Nordlys in the popup",
                );
                true
            }),
        ),
        (
            "tier confirmed",
            Box::new(|_, _, _| {
                if view().model != "Nordlys" || !sent(1, "research", "") {
                    return false;
                }
                check_chat("Nordlys");
                check(press(&pill()), "reopen the picker for this tier");
                true
            }),
        ),
        (
            "reasoning efforts",
            Box::new(move |_, window, elapsed| {
                if elapsed < Duration::from_millis(250) {
                    return false;
                }
                let bridge = window.global::<MentionBridge>();
                check(
                    bridge.get_effort_labels().row_count() == 3 && bridge.get_effort_index() == 1,
                    "enabled tier starts with medium selected",
                );
                shot(&enabled, "tiers-03-effort");
                check(press("composer-effort-choice:2"), "select high effort");
                true
            }),
        ),
        (
            "effort confirmed",
            Box::new(|app, _, _| {
                if !app
                    .engine
                    .borrow()
                    .roster()
                    .find("rachel")
                    .is_some_and(|a| a.effort == "high")
                    || !sent(2, "research", "high")
                {
                    return false;
                }
                check_chat("Nordlys");
                headless::press(slint::platform::Key::Escape);
                true
            }),
        ),
        (
            "open profile",
            Box::new(|_, window, _| {
                window
                    .global::<ProfileBridge>()
                    .invoke_open_for_pane(app_now().active_id());
                true
            }),
        ),
        (
            "tier profile",
            Box::new(move |_, window, elapsed| {
                let profile_bridge = window.global::<ProfileBridge>();
                if window.get_overlay() != "profile" || elapsed < Duration::from_millis(500) {
                    return false;
                }
                let info = profile_bridge.get_info();
                check(
                    info.tiered && !info.backend_shown && info.backend.is_empty(),
                    "profile omits backend controls",
                );
                check(
                    info.model_index == 1
                        && info.effort_index == 2
                        && profile_bridge.get_models().row_count() == 3,
                    "profile follows the live tier and effort",
                );
                crate::profile_view::key(window, "profile-section", Some(8));
                crate::profile_view::key(window, "profile-down", None);
                true
            }),
        ),
        (
            "profile tier keyboard selection",
            Box::new(move |_, window, elapsed| {
                if elapsed < Duration::from_millis(350) {
                    return false;
                }
                let profile_bridge = window.global::<ProfileBridge>();
                check(profile_bridge.get_cursor() == "effort", "enabled effort is keyboard reachable");
                shot(&profile, "tiers-04-profile");
                crate::profile_view::key(window, "profile-section", Some(8));
                crate::profile_view::key(window, "profile-right", None);
                true
            }),
        ),
        (
            "effort removed",
            Box::new(|app, window, _| {
                let profile = window.global::<ProfileBridge>();
                let confirmed = app.engine.borrow().roster().find("rachel")
                    .is_some_and(|agent| agent.model == "quiet");
                if !confirmed || profile.get_info().model_index != 2 || !sent(3, "quiet", "") {
                    return false;
                }
                check(
                    profile.get_efforts().row_count() == 0,
                    "unsupported tier removes stale effort",
                );
                crate::profile_view::key(window, "profile-section", Some(8));
                crate::profile_view::key(window, "profile-down", None);
                check(profile.get_cursor() == "heartbeat", "keyboard skips unsupported effort");
                profile.invoke_close();
                true
            }),
        ),
        (
            "updated chat",
            Box::new(move |_, window, elapsed| {
                if !window.get_overlay().is_empty()
                    || view().model != "Côte sud"
                    || elapsed < Duration::from_millis(300)
                {
                    return false;
                }
                check_chat("Côte sud");
                check_window_size_free(window, "after changing tier in the profile");
                shot(&out, "tiers-05-updated");
                crate::launch_view::open_instant(&app_now(), window);
                true
            }),
        ),
        (
            "new chat defaults",
            Box::new(|_, window, _| {
                let hub = window.global::<LaunchHub>();
                if !hub.get_instant_open() {
                    return false;
                }
                check(
                    hub.get_instant_tiered()
                        && hub.get_instant_model_label() == "Atelier"
                        && hub.get_instant_backend_label() == "Atelier",
                    "new chat uses the default tier label",
                );
                let picker = window.global::<MentionBridge>();
                let id = app_now().active_id();
                picker.invoke_open_model_popover(id.clone());
                picker.invoke_pick_model(id.clone(), 1);
                check(picker.get_effort_index() == 1, "new chat enabled tier uses medium effort");
                picker.invoke_pick_effort(id.clone(), 2);
                check(hub.get_instant_model_label() == "Nordlys",
                    "effort stays out of the new chat pill");
                picker.invoke_pick_model(id.clone(), 2);
                check(hub.get_instant_model_label() == "Côte sud" && picker.get_effort_labels().row_count() == 0,
                    "new chat tier switch clears unsupported effort");
                check(posts("/agent-llm").len() == 3, "no duplicate writes");
                true
            }),
        ),
    ];
    run_stages(stages);
}
