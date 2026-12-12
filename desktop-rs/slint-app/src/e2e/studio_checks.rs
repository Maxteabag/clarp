//! Open both real pickers, choose a late catalog entry and keep a valid
//! draft across a restart. The fake Host never receives theme documents.
use super::{Stage, check, run_stages, shot};
use crate::{AppWindow, ChatLook, Design, Look, Palette, Studio, headless};
use clarp_core::reading_theme::{self, CUSTOM_ID, CUSTOM_KEY};
use slint::{ComponentHandle, Model, platform::Key};
use std::time::Duration;

// Re-read the cursor after each key. Results may be re-ranked while typing,
// and Settings skips section headings when moving between rows.
fn activate_row(current: i32, target: Option<usize>) -> bool {
    let Some(target) = target else { return false };
    let target = target as i32;
    if current == target {
        headless::press(Key::Return);
        return true;
    }
    headless::press(if current < target {
        Key::DownArrow
    } else {
        Key::UpArrow
    });
    false
}

fn activate_setting(w: &AppWindow, id: &str) -> bool {
    if w.get_surface() != "settings" || !w.get_settings_focused() || w.get_switcher_open() {
        return false;
    }
    let target = w.get_setting_rows().iter().position(|row| row.id == id);
    activate_row(w.get_setting_current(), target)
}

pub(super) fn start(out: String) {
    if std::env::var("CLARP_CHECK_PASS").as_deref() == Ok("restart") {
        return run_stages(vec![(
            "restored",
            Box::new(|app, w, elapsed| {
                if elapsed < Duration::from_millis(500) {
                    return false;
                }
                check(
                    app.engine.borrow().reading_theme() == CUSTOM_ID,
                    "Studio selection survived restart",
                );
                check(
                    reading_theme::effective(CUSTOM_ID)["label"] == "Juniper",
                    "restored the verified document",
                );
                check(
                    w.global::<Design>().get_stream() == "log",
                    "restored visual grammar",
                );
                true
            }),
        )]);
    }
    let picker = out.clone();
    let invalid = out.clone();
    let stages: Vec<Stage> = vec![
        (
            "open",
            Box::new(|app, _, _| {
                if app.engine.borrow().connection_state() != "live" {
                    return false;
                }
                headless::press_with(&[Key::Control], "k");
                true
            }),
        ),
        (
            "query",
            Box::new(|_, w, _| {
                if !w.get_switcher_open() {
                    return false;
                }
                headless::type_text("reading theme");
                true
            }),
        ),
        (
            "open picker",
            Box::new(|_, w, _| {
                if w.get_switcher_query() != "reading theme" {
                    return false;
                }
                let target = w
                    .get_switcher_rows()
                    .iter()
                    .position(|row| row.adjustable && row.sample.present);
                activate_row(w.get_switcher_current(), target)
            }),
        ),
        (
            "all entries",
            Box::new(move |_, w, elapsed| {
                if !w.get_switcher_open() || elapsed < Duration::from_millis(550) {
                    return false;
                }
                let rows = w.get_switcher_rows();
                check(
                    rows.row_count() == reading_theme::themes().len(),
                    "all presets are available",
                );
                check(
                    rows.iter()
                        .all(|r| r.sample.present && !r.sample.tagline.is_empty()),
                    "each preset has a swatch and tagline",
                );
                check(
                    rows.row_data(w.get_switcher_current() as usize)
                        .is_some_and(|r| !r.value.is_empty()),
                    "Ctrl+K opens on the current preset",
                );
                shot(&picker, "theme-picker");
                headless::type_text("cyber terminal");
                true
            }),
        ),
        (
            "select",
            Box::new(|_, w, _| {
                if w.get_switcher_query() != "cyber terminal"
                    || w.get_switcher_rows().row_count() != 1
                {
                    return false;
                }
                headless::press(Key::Return);
                true
            }),
        ),
        (
            "live",
            Box::new(|app, w, elapsed| {
                if w.get_switcher_open() || elapsed < Duration::from_millis(500) {
                    return false;
                }
                check(
                    app.engine.borrow().reading_theme() == "cyber-terminal",
                    "Ctrl+K changes the theme live",
                );
                check(
                    w.global::<Design>().get_stream() == "log",
                    "stream grammar switched",
                );
                let motion = w.global::<ChatLook>();
                motion.set_reduced_motion(true);
                check(
                    w.global::<Design>().get_duration() == 0
                        && w.global::<Look>().get_t_fast() == 0,
                    "reduce motion collapses both durations",
                );
                motion.set_reduced_motion(false);
                headless::press_with(&[Key::Control], ",");
                true
            }),
        ),
        (
            "search Settings",
            Box::new(|_, w, _| {
                if w.get_surface() != "settings" || !w.get_settings_focused() {
                    return false;
                }
                headless::press("/");
                true
            }),
        ),
        (
            "find both theme controls",
            Box::new(|_, w, _| {
                if !w.get_settings_search_focused() {
                    return false;
                }
                headless::type_text("theme");
                headless::press(Key::Return);
                true
            }),
        ),
        (
            "settings picker",
            Box::new(|_, w, _| {
                w.get_settings_query() == "theme" && activate_setting(w, "reading-theme")
            }),
        ),
        (
            "current",
            Box::new(|_, w, elapsed| {
                if !w.get_switcher_open() || elapsed < Duration::from_millis(500) {
                    return false;
                }
                let current = w
                    .get_switcher_rows()
                    .row_data(w.get_switcher_current() as usize);
                check(
                    current.is_some_and(|r| {
                        r.sample.present
                            && !r.value.is_empty()
                            && r.label.contains("Cyber Terminal")
                    }),
                    "Settings opens on the current theme",
                );
                headless::press(Key::Escape);
                true
            }),
        ),
        (
            "back to Settings",
            Box::new(|_, w, _| {
                if w.get_switcher_open() || !w.get_settings_focused() {
                    return false;
                }
                check(
                    w.get_surface() == "settings"
                        && w.get_setting_rows()
                            .row_data(w.get_setting_current() as usize)
                            .is_some_and(|r| r.id == "reading-theme"),
                    "Escape returns to the Theme row in Settings",
                );
                true
            }),
        ),
        (
            "studio",
            Box::new(|_, w, _| activate_setting(w, "theme-studio")),
        ),
        (
            "draft",
            Box::new(move |_, w, elapsed| {
                if w.get_overlay() != "theme-studio" || elapsed < Duration::from_millis(550) {
                    return false;
                }
                let studio = w.global::<Studio>();
                check(
                    studio.get_valid() && studio.get_feedback().contains("Lc"),
                    "initial draft has measured feedback",
                );
                shot(&out, "theme-studio");
                let mut broken = reading_theme::theme("cyber-terminal").clone();
                broken.insert("text".into(), broken["window"].clone());
                studio.set_source(serde_json::to_string_pretty(&broken).unwrap().into());
                studio.invoke_edited(studio.get_source());
                studio.invoke_apply();
                true
            }),
        ),
        (
            "rejected",
            Box::new(move |app, w, elapsed| {
                if elapsed < Duration::from_millis(500) {
                    return false;
                }
                let studio = w.global::<Studio>();
                check(
                    !studio.get_valid() && studio.get_feedback().contains("APCA"),
                    "invalid text shows measured diagnostic",
                );
                check(
                    app.engine.borrow().settings().get(CUSTOM_KEY).is_none(),
                    "rejected draft made no settings write",
                );
                shot(&invalid, "theme-rejected");
                let mut valid = reading_theme::theme("cyber-terminal").clone();
                valid.insert("label".into(), "Juniper".into());
                studio.set_source(serde_json::to_string_pretty(&valid).unwrap().into());
                studio.invoke_edited(studio.get_source());
                studio.invoke_apply();
                true
            }),
        ),
        (
            "saved",
            Box::new(|app, w, _| {
                if !w.get_overlay().is_empty() {
                    return false;
                }
                check(
                    app.engine.borrow().reading_theme() == CUSTOM_ID,
                    "applied Studio theme",
                );
                let accent = reading_theme::theme("cyber-terminal")["accent"]
                    .as_str()
                    .and_then(crate::view::color);
                check(
                    Some(w.global::<Palette>().get_accent()) == accent,
                    "custom accent reached the live palette",
                );
                true
            }),
        ),
    ];
    run_stages(stages);
}
