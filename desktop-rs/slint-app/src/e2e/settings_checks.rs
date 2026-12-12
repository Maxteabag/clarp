//! Settings scopes, keyboard navigation and unified search.

use std::time::Duration;

use slint::Model;

use super::{Stage, check, control, report, run_stages, shot};
use crate::headless;

/// `--check settings --out DIR`: Ctrl+, opens the surface with the Host's
/// status, the keyboard moves over the rows that do something, Space and
/// Left/Right change them, and Escape goes back to the chat.
pub fn settings_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    let out3 = out.clone();
    fn row(window: &crate::AppWindow, label: &str) -> Option<crate::SettingRow> {
        window.get_setting_rows().iter().find(|r| r.label == label)
    }
    fn current(window: &crate::AppWindow) -> String {
        window.get_setting_rows().row_data(window.get_setting_current() as usize).map(|r| r.label.to_string()).unwrap_or_default()
    }
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, _window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused || app.engine.borrow().connection_state() != "live" {
                return false;
            }
            headless::press_with(&[Key::Control], ",");
            true
        })),
        ("open", Box::new(|app, window, _| {
            if window.get_surface() != "settings" || !window.get_settings_focused() || app.engine.borrow().host_status_loading() {
                return false;
            }
            check(window.get_keyboard_mode() == "SETTINGS", "Ctrl+, opens the settings with the keyboard in them");
            check(window.get_settings_scope() == "client", "This Computer is selected initially");
            check(row(window, "Diagnostics").is_none(), "the Host's diagnostics stay off the local page");
            check(app.engine.borrow().connection_state() == "live" && window.get_settings_host_connected(),
                "the connection indicator shows the live Host");
            let page = window.get_setting_rows();
            let disclosures: Vec<_> = page.iter().filter(|r| r.kind == "disclosure").collect();
            check(!disclosures.is_empty() && disclosures.iter().all(|r| !r.description.is_empty() && r.id.starts_with("disclosure:")),
                "each collapsed group describes what it contains");
            headless::press("2");
            true
        })),
        ("host", Box::new(|app, window, _| {
            if window.get_settings_scope() != "host" {
                return false;
            }
            // The fake Host's health omits `ready`.
            check(row(window, "Timestamps").is_none(), "2 hides local preferences");
            check(row(window, "Diagnostics").is_some_and(|r| r.detail == "Needs attention"),
                &format!("the Host's diagnostics show: {:?}", row(window, "Diagnostics").map(|r| r.detail)));
            let engine = row(window, "Voice engine");
            check(engine.is_some_and(|r| r.id == "voice-provider" && r.detail == "elevenlabs"), "and its voice engine");
            check(row(window, "TTS queue").is_some_and(|r| r.detail.contains("pending")), "and its speech queue");
            app.engine.borrow_mut().set_outage_grace(Duration::from_millis(400));
            check(control("/__control/outage", &serde_json::json!({"seconds": 600})).is_ok(), "the Host goes away");
            true
        })),
        ("reconnecting", Box::new(|app, window, _| {
            if app.engine.borrow().connection_state() != "reconnecting" {
                return false;
            }
            check(!window.get_settings_host_connected(), "the indicator clears while reconnecting");
            check(control("/__control/outage", &serde_json::json!({"seconds": 0})).is_ok(), "the Host comes back");
            let url = app.engine.borrow().base_url().to_owned();
            app.engine.borrow_mut().host_try_again(&url);
            true
        })),
        ("recovered", Box::new(|app, window, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(window.get_settings_host_connected(), "the indicator updates without reopening Settings");
            headless::press("1");
            true
        })),
        ("client", Box::new(move |app, window, _| {
            if window.get_settings_scope() != "client" || !window.get_settings_focused() {
                return false;
            }
            check(row(window, "Activity bar").is_none(), "1 restores the collapsed local page");
            check(current(window) == "Timestamps", &format!("the first row that does something is current: {}", current(window)));
            let all = crate::settings_view::rows(app);
            let undescribed: Vec<String> = all
                .iter()
                .filter(|r| {
                    r.kind != "section"
                        && r.kind != "info"
                        && (r.description.is_empty()
                            || (!matches!(r.id.as_str(), "edit-keymap" | "switcher") && crate::catalogue::setting(&r.id).is_none()))
                })
                .map(|r| r.label.to_string())
                .collect();
            check(undescribed.is_empty(), &format!("every setting says what it does: {undescribed:?}"));
            check(all.iter().all(|r| r.id != "explorer"), "the sidebar toggle stays out of persistent settings");
            for id in ["nav-rail", "shortcut-bar", "live-preview", "ui-scale", "double-press"] {
                check(all.iter().any(|r| r.id == id), &format!("{id} is a setting"));
            }
            shot(&out2, "settings-01");
            headless::press(" ");
            true
        })),
        ("toggled", Box::new(|app, window, _| {
            if !row(window, "Timestamps").is_some_and(|r| r.on) {
                return false;
            }
            check(app.prefs.borrow().timestamps, "Space switches the current row");
            headless::press(Key::DownArrow);
            check(current(window) == "Show when ready", "Down moves to the next visible control");
            headless::press(Key::DownArrow);
            true
        })),
        ("moved", Box::new(|_, window, _| {
            if current(window) != "Tool activity" {
                return false;
            }
            check(true, "Down reaches Tool activity");
            headless::press(Key::RightArrow);
            true
        })),
        ("stepped", Box::new(|app, window, _| {
            if app.engine.borrow().activity_mode() != 1 {
                return false;
            }
            check(row(window, "Tool activity").is_some_and(|r| r.detail == "Always visible"), "Right steps a choice");
            headless::press("/");
            true
        })),
        ("search", Box::new(|_, window, _| {
            if !window.get_settings_search_focused() {
                return false;
            }
            check(window.get_keyboard_mode() == "SETTINGS-SEARCH", "/ goes to the search");
            headless::type_text("hide");
            true
        })),
        ("found", Box::new(move |_, window, elapsed| {
            if window.get_settings_query() != "hide" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let labels: Vec<String> = window.get_setting_rows().iter().map(|r| r.label.to_string()).collect();
            check(labels.first().map(String::as_str) == Some("Activity bar"), &format!("\"hide\" puts the activity bar first: {labels:?}"));
            check(labels.len() < 12, &format!("and leaves out what does not match: {} rows", labels.len()));
            shot(&out3, "settings-02-search");
            headless::press(Key::Return);
            true
        })),
        ("results", Box::new(|_, window, _| {
            if !window.get_settings_focused() {
                return false;
            }
            check(current(window) == "Activity bar", &format!("Enter goes to the best match: {}", current(window)));
            headless::press(" ");
            true
        })),
        ("rail toggled", Box::new(|_, window, _| {
            if !window.get_nav_rail_visible() {
                return false;
            }
            check(row(window, "Activity bar").is_some_and(|r| r.on), "Space shows the activity bar, the search kept");
            headless::press(Key::Delete);
            true
        })),
        ("rail reset", Box::new(|_, window, _| {
            if window.get_nav_rail_visible() {
                return false;
            }
            check(row(window, "Activity bar").is_some_and(|r| !r.on), "Delete puts its default back: the activity bar hides");
            window.invoke_focus_settings_search();
            true
        })),
        ("clear", Box::new(|_, window, _| {
            if !window.get_settings_search_focused() {
                return false;
            }
            headless::press(Key::Escape);
            true
        })),
        ("cleared", Box::new(|_, window, _| {
            if !window.get_settings_query().is_empty() || !window.get_settings_focused() {
                return false;
            }
            check(row(window, "Timestamps").is_some() && row(window, "Diagnostics").is_none() && row(window, "Activity bar").is_none(),
                "Escape in the search restores the local page with its groups collapsed");
            headless::press("/");
            true
        })),
        ("colapse", Box::new(|_, window, _| {
            if !window.get_settings_search_focused() {
                return false;
            }
            headless::type_text("colapse");
            true
        })),
        ("forgiven", Box::new(|_, window, elapsed| {
            if window.get_settings_query() != "colapse" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let labels: Vec<String> = window.get_setting_rows().iter().take(3).map(|r| r.label.to_string()).collect();
            check(labels.iter().any(|l| l == "Activity bar"), &format!("the typo \"colapse\" finds it too: {labels:?}"));
            headless::press(Key::Escape);
            true
        })),
        ("list", Box::new(|_, window, _| {
            if !window.get_settings_focused() {
                return false;
            }
            headless::press(Key::Escape);
            true
        })),
        ("back", Box::new(|_, window, _| {
            if window.get_surface() != "chats" || !report().composer_focused {
                return false;
            }
            check(window.get_sidebar_visible(), "Escape goes back to the chat, ready to type");
            headless::press_with(&[Key::Control], "b");
            true
        })),
        ("hide sidebar", Box::new(|_, window, _| {
            if window.get_sidebar_visible() {
                return false;
            }
            headless::press_with(&[Key::Control], "b");
            true
        })),
        ("show sidebar", Box::new(|_, window, _| {
            if !window.get_sidebar_visible() {
                return false;
            }
            check(true, "Ctrl+B hides and restores the sidebar");
            true
        })),
    ];
    run_stages(stages);
}
