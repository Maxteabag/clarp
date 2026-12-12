use super::*;

/// `--check switcher --out DIR`: Ctrl+K opens it from the composer, typing
/// ranks agents first, Up/Down/Enter choose, commands and settings run, and
/// Escape closes it with the composer's keyboard back.
pub(super) fn switcher_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    let out3 = out.clone();
    let out4 = out.clone();
    let theme_before = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let theme_before2 = theme_before.clone();
    fn first(window: &crate::AppWindow) -> String {
        window.get_switcher_rows().row_data(0).map(|r| format!("{}:{}", r.kind, r.label)).unwrap_or_default()
    }
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, _window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("open", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.get_keyboard_mode() == "MODAL", "Ctrl+K opens the switcher over everything");
            check(first(window).starts_with("command:"), &format!("with no query, commands come first: {}", first(window)));
            headless::press(Key::DownArrow);
            true
        })),
        ("down", Box::new(|_, window, _| {
            if window.get_switcher_current() != 1 {
                return false;
            }
            headless::press(Key::UpArrow);
            true
        })),
        ("up", Box::new(|_, window, _| {
            if window.get_switcher_current() != 0 {
                return false;
            }
            check(true, "Up and Down move the selection");
            headless::type_text("mik");
            true
        })),
        ("typed", Box::new(move |_, window, elapsed| {
            if window.get_switcher_query() != "mik" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "agent:Mike", &format!("typing puts the matching agent first: {}", first(window)));
            shot(&out2, "switcher-01-search");
            headless::press(Key::Return);
            true
        })),
        ("agent chosen", Box::new(|app, window, _| {
            if window.get_switcher_open() || app.engine.borrow().selected_session() != "mike" || !report().composer_focused {
                return false;
            }
            check(true, "Enter opens the agent, ready to type");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("reopened", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.get_switcher_query().is_empty(), "the switcher reopens empty");
            headless::type_text("split right");
            true
        })),
        ("command", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "split right" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "command:Split right", &format!("every term must match: {}", first(window)));
            headless::press(Key::Return);
            true
        })),
        ("split", Box::new(|app, window, _| {
            if window.get_switcher_open() || app.engine.borrow().panes().pane_count() != 2 {
                return false;
            }
            check(true, "choosing a command runs it");
            check(rows(window).iter().all(|r| r.stamp.is_empty()), "timestamps are off by default");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("hide", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("hide");
            true
        })),
        ("activity bar", Box::new(move |_, window, elapsed| {
            if window.get_switcher_query() != "hide" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let top: Vec<String> = window.get_switcher_rows().iter().take(3).map(|r| r.label.to_string()).collect();
            let at = top.iter().position(|l| l == "Activity bar");
            check(at.is_some(), &format!("\"hide\" finds the activity bar in the top three: {top:?}"));
            let row = window.get_switcher_rows().iter().find(|r| r.label == "Activity bar");
            check(row.as_ref().is_some_and(|r| r.detail.contains("far left")), "with its description under it");
            check(row.as_ref().is_some_and(|r| r.value == "Off"), &format!("and its value: {:?}", row.as_ref().map(|r| r.value.clone())));
            shot(&out3, "switcher-02-hide");
            window.invoke_switcher_moved(at.unwrap_or(0) as i32);
            headless::press(Key::Return);
            true
        })),
        // Ctrl+K again once the composer has the keyboard back: a key pressed
        // while the switcher is still handing it over has nowhere to go.
        ("rail shown", Box::new(|_, window, elapsed| {
            if window.get_switcher_open() || !window.get_nav_rail_visible() || !report().composer_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, "Enter on it shows the activity bar");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("typo", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("colapse");
            true
        })),
        ("forgiven", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "colapse" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let top: Vec<String> = window.get_switcher_rows().iter().take(3).map(|r| r.label.to_string()).collect();
            check(top.iter().any(|l| l == "Activity bar"), &format!("the typo \"colapse\" still finds it: {top:?}"));
            let value = window.get_switcher_rows().iter().find(|r| r.label == "Activity bar").map(|r| r.value.to_string());
            check(value.as_deref() == Some("On"), &format!("now on: {value:?}"));
            headless::press(Key::Escape);
            true
        })),
        ("settings", Box::new(|_, window, elapsed| {
            if window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("timestamps", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("timestamps");
            true
        })),
        ("toggle", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "timestamps" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "command:Timestamps", &format!("a setting is found by its name: {}", first(window)));
            headless::press(Key::Return);
            true
        })),
        ("stamps", Box::new(|_, window, elapsed| {
            if window.get_switcher_open() || rows(window).iter().all(|r| r.stamp.is_empty()) || !report().composer_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, "the setting applies at once");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("theme", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("reading theme");
            true
        })),
        ("picker", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "reading theme" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "command:Theme", &format!("a setting with choices: {}", first(window)));
            let value = window.get_switcher_rows().row_data(0).map(|r| r.value.to_string()).unwrap_or_default();
            check(!value.is_empty(), &format!("shows the chosen one: {value:?}"));
            headless::press(Key::Return);
            true
        })),
        ("choices", Box::new(move |_, window, elapsed| {
            if !window.get_switcher_placeholder().starts_with("Theme") || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.get_switcher_open(), "Enter on it lists its choices in the switcher");
            let current = window.get_switcher_rows().row_data(window.get_switcher_current().max(0) as usize).map(|r| r.value.to_string());
            check(current.as_deref() == Some("Current"), &format!("starting on the current one: {current:?}"));
            shot(&out4, "switcher-03-picker");
            headless::press(Key::Escape);
            true
        })),
        ("picker escape", Box::new(|_, window, elapsed| {
            if window.get_switcher_placeholder().starts_with("Theme") || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.get_switcher_open(), "Escape in the choices goes back to everything, still open");
            headless::type_text("reading theme");
            true
        })),
        ("picker again", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "reading theme" || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::press(Key::Return);
            true
        })),
        ("choose", Box::new(move |app, window, elapsed| {
            if !window.get_switcher_placeholder().starts_with("Theme") || elapsed < Duration::from_millis(200) {
                return false;
            }
            *theme_before.borrow_mut() = app.engine.borrow().reading_theme();
            let last = window.get_switcher_current() + 1 >= window.get_switcher_rows().row_count() as i32;
            headless::press(if last { Key::UpArrow } else { Key::DownArrow });
            headless::press(Key::Return);
            true
        })),
        ("theme chosen", Box::new(move |app, window, elapsed| {
            if window.get_switcher_open() || app.engine.borrow().reading_theme() == *theme_before2.borrow() || !report().composer_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, "Enter on another choice applies it");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("font size", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("font size");
            true
        })),
        ("font size row", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "font size" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "command:Font size", &format!("Ctrl+K has the font size: {}", first(window)));
            let value = window.get_switcher_rows().row_data(0).map(|r| r.value.to_string()).unwrap_or_default();
            check(value.ends_with("px · theme default"), &format!("at the theme's size: {value:?}"));
            headless::press(Key::Return);
            true
        })),
        ("font sizes", Box::new(|_, window, elapsed| {
            if !window.get_switcher_placeholder().starts_with("Font size") || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::type_text("18");
            true
        })),
        ("18 px", Box::new(|_, window, elapsed| {
            if window.get_switcher_query() != "18" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(first(window) == "command:18 px", &format!("its sizes are listed: {}", first(window)));
            headless::press(Key::Return);
            true
        })),
        ("sized", Box::new(|app, window, elapsed| {
            let size = {
                let engine = app.engine.borrow();
                engine.font_override(&engine.reading_theme()).and_then(|f| f.size)
            };
            if window.get_switcher_open() || size != Some(18.0) || !report().composer_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, "choosing 18 px sets the chat's font size");
            // A number steps from where it is: back to the theme's size, then +1.
            let size = || {
                let app = app_now();
                let engine = app.engine.borrow();
                let size = engine.font_override(&engine.reading_theme()).and_then(|f| f.size);
                size
            };
            let theme_size = {
                let engine = app.engine.borrow();
                clarp_core::reading_theme::theme(&engine.reading_theme()).get("fontPixelSize").and_then(|v| v.as_f64()).unwrap_or(15.0)
            };
            let Some(setting) = crate::catalogue::setting("font-size") else {
                check(false, "font-size is registered");
                return true;
            };
            check(setting.reset(&app_now(), window) && size().is_none(), "Delete's reset goes back to the theme's own size");
            setting.change(&app_now(), window, 1);
            check(size() == Some(theme_size + 1.0), &format!("+ from the theme's {theme_size} px is one larger: {:?}", size()));
            setting.change(&app_now(), window, -100);
            check(size() == Some(11.0), &format!("and the bottom is clamped at 11 px: {:?}", size()));
            setting.reset(&app_now(), window);
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("escape", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::press(Key::Escape);
            true
        })),
        ("closed", Box::new(|_, window, _| {
            if window.get_switcher_open() || !report().composer_focused {
                return false;
            }
            check(true, "Escape closes it and gives the composer the keyboard back");
            window.invoke_open_switcher();
            true
        })),
        ("outside", Box::new(|_, window, elapsed| {
            if !window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            window.invoke_switcher_dismissed();
            check(!window.get_switcher_open(), "a click outside closes it");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check settings --out DIR`: Ctrl+, opens the surface with the Host's
/// status, the keyboard moves over the rows that do something, Space and
/// Left/Right change them, and Escape goes back to the chat.
pub(super) fn settings_check(out: String) {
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
            if !open || !report().composer_focused {
                return false;
            }
            headless::press_with(&[Key::Control], ",");
            true
        })),
        ("open", Box::new(move |app, window, _| {
            if window.get_surface() != "settings" || !window.get_settings_focused() || app.engine.borrow().host_status_loading() {
                return false;
            }
            check(window.get_keyboard_mode() == "SETTINGS", "Ctrl+, opens the settings with the keyboard in them");
            // The fake Host's health has no `ready`, which QML also shows as needing attention.
            check(row(window, "Diagnostics").is_some_and(|r| r.detail == "Needs attention"), &format!("the Host's diagnostics show: {:?}", row(window, "Diagnostics").map(|r| r.detail)));
            check(row(window, "Voice provider").is_some_and(|r| r.detail == "elevenlabs"), "and its voice provider");
            check(row(window, "TTS queue").is_some_and(|r| r.detail.contains("pending")), "and its speech queue");
            check(current(window) == "Timestamps", &format!("the first row that does something is current: {}", current(window)));
            let undescribed: Vec<String> = window
                .get_setting_rows()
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
            for id in ["nav-rail", "explorer", "shortcut-bar", "live-preview", "ui-scale", "double-press"] {
                check(window.get_setting_rows().iter().any(|r| r.id == id), &format!("{id} is a setting"));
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
            headless::press(Key::DownArrow);
            headless::press(Key::DownArrow);
            true
        })),
        ("moved", Box::new(|_, window, _| {
            if current(window) != "Tool activity" {
                return false;
            }
            check(true, "Down skips section titles");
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
            check(row(window, "Diagnostics").is_some(), "Escape in the search brings every row back");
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
            check(true, "Escape goes back to the chat, ready to type");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check keymap --out DIR`: Ctrl+Alt+, opens the editor; from its keys
/// alone, next agent gets Ctrl+J (taken over from next attention) and a
/// double press of Right, a reserved key is refused, and both work: Ctrl+J
/// from the composer, Right Right from the chat, while a single Right
/// keeps moving the composer's cursor. The second pass (`restart`) is the
/// app started again on the same settings.
pub(super) fn keymap_check(out: String) {
    use slint::platform::Key;
    if std::env::var("CLARP_CHECK_PASS").as_deref() == Ok("restart") {
        return keymap_restart_check();
    }
    let out2 = out.clone();
    fn current(window: &crate::AppWindow) -> Option<crate::KeymapRow> {
        window.global::<crate::KeymapBridge>().get_rows().iter().find(|r| r.current)
    }
    fn bar(window: &crate::AppWindow) -> Vec<String> {
        window.get_hints().iter().map(|h| format!("{} {}", h.keys, h.label).trim().to_owned()).collect()
    }
    fn selected() -> String {
        app_now().engine.borrow().selected_session().to_owned()
    }
    let first = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let (first2, first3, first4, first5) = (first.clone(), first.clone(), first.clone(), first.clone());
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, _window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            headless::press_with(&[Key::Control, Key::Alt], ",");
            true
        })),
        ("open", Box::new(|_, window, elapsed| {
            if window.get_overlay() != "keymap" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.global::<crate::KeymapBridge>().get_rows().row_count() > 0 && window.global::<crate::KeymapBridge>().get_context() == "Everywhere", "Ctrl+Alt+, opens the key bindings, everywhere first");
            check(window.global::<crate::KeymapBridge>().get_profile().contains("\"version\": 2"), "with the profile");
            check(bar(window).iter().any(|h| h == "Enter Add key") && !bar(window).iter().any(|h| h.ends_with("Reset")), &format!("the bar has the editor's keys that work: {:?}", bar(window)));
            headless::press("/");
            headless::type_text("next agent");
            headless::press(Key::Return);
            true
        })),
        ("found", Box::new(|_, window, _| {
            if current(window).is_none_or(|r| r.action != "next-agent") {
                return false;
            }
            check(true, "/ finds Next agent");
            headless::press(Key::Return);
            true
        })),
        ("capturing", Box::new(|_, window, _| {
            if !window.global::<crate::KeymapBridge>().get_status().contains("Press a key") {
                return false;
            }
            check(bar(window).iter().any(|h| h == "Esc Cancel"), "Enter waits for a key");
            headless::press_with(&[Key::Control], "j");
            true
        })),
        ("clash", Box::new(|_, window, _| {
            if window.global::<crate::KeymapBridge>().get_error().is_empty() {
                return false;
            }
            let error = window.global::<crate::KeymapBridge>().get_error();
            check(error.contains("Ctrl+J already runs Next attention in Everywhere"), &format!("the clash is shown: {error}"));
            check(bar(window).iter().any(|h| h == "Enter Take it over"), "and how to resolve it");
            headless::press(Key::Return);
            true
        })),
        ("taken", Box::new(|_, window, _| {
            if current(window).is_none_or(|r| !r.keys.contains("Ctrl+J")) {
                return false;
            }
            check(window.global::<crate::KeymapBridge>().get_error().is_empty() && current(window).is_some_and(|r| r.custom), "Enter takes Ctrl+J over");
            headless::press(Key::Return);
            true
        })),
        ("capture double", Box::new(|_, window, _| {
            if !window.global::<crate::KeymapBridge>().get_status().contains("Press a key") {
                return false;
            }
            headless::press(Key::RightArrow);
            headless::press(Key::RightArrow);
            true
        })),
        ("double", Box::new(|_, window, _| {
            if current(window).is_none_or(|r| !r.keys.contains("Right ×2")) {
                return false;
            }
            let keys = current(window).map(|r| r.keys.to_string()).unwrap_or_default();
            check(keys == "Ctrl+J  ·  Right ×2", &format!("Right twice quickly is a double press, kept beside Ctrl+J: {keys}"));
            headless::press(Key::Return);
            true
        })),
        ("reserved capture", Box::new(|_, window, _| {
            if !window.global::<crate::KeymapBridge>().get_status().contains("Press a key") {
                return false;
            }
            headless::press_with(&[Key::Control], "v");
            true
        })),
        ("reserved", Box::new(move |_, window, elapsed| {
            if !window.global::<crate::KeymapBridge>().get_error().contains("reserved") || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(true, &format!("a text editing key is refused: {}", window.global::<crate::KeymapBridge>().get_error()));
            shot(&out2, "keymap-01");
            headless::press(Key::Escape);
            true
        })),
        ("closed", Box::new(move |app, window, _| {
            if !window.get_overlay().is_empty() || !report().composer_focused {
                return false;
            }
            let saved = app.engine.borrow().settings().get("keymap/bindings").cloned().unwrap_or_default();
            check(saved["next-agent"]["main"]["add"] == serde_json::json!(["Ctrl+J", "Right Right"]), &format!("both bindings are kept in settings: {saved}"));
            check(saved["next-attention"]["main"]["remove"] == serde_json::json!(["Ctrl+J"]), "next attention gave Ctrl+J up");
            *first.borrow_mut() = selected();
            headless::press_with(&[Key::Control], "j");
            true
        })),
        ("ctrl+j", Box::new(move |_, _window, _| {
            if selected() == *first2.borrow() {
                return false;
            }
            check(report().composer_focused, &format!("Ctrl+J goes from {} to the next agent, {}, the keyboard still in the composer", first2.borrow(), selected()));
            headless::type_text("ab");
            headless::press(Key::LeftArrow);
            headless::type_text("X");
            headless::press(Key::RightArrow);
            headless::type_text("Y");
            true
        })),
        ("typed", Box::new(|_, _window, _| {
            if app_now().active_draft() != "aXbY" {
                return false;
            }
            check(true, "a single Right moves the composer's cursor, at once");
            headless::press(Key::RightArrow);
            headless::press(Key::RightArrow);
            true
        })),
        ("composer double", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(500) {
                return false;
            }
            check(selected() != *first3.borrow() && app_now().active_draft() == "aXbY", "Right Right in the composer only moves the cursor");
            headless::press(Key::Escape);
            true
        })),
        ("chat", Box::new(|_, window, _| {
            if window.get_keyboard_mode() != "CHAT" {
                return false;
            }
            headless::press(Key::RightArrow);
            true
        })),
        ("single right", Box::new(move |_, window, elapsed| {
            if elapsed < Duration::from_millis(500) {
                return false;
            }
            check(window.get_keyboard_mode() == "CHAT" && selected() != *first4.borrow(), "a single Right in the chat jumps nowhere");
            headless::press(Key::RightArrow);
            headless::press(Key::RightArrow);
            true
        })),
        ("right right", Box::new(move |_, window, _| {
            if selected() != *first5.borrow() {
                return false;
            }
            check(window.get_keyboard_mode() == "CHAT", "Right Right in the chat goes to the next agent, the keyboard still in the chat");
            headless::press_with(&[Key::Control], "k");
            true
        })),
        ("switcher", Box::new(|_, window, _| {
            if !window.get_switcher_open() {
                return false;
            }
            headless::type_text("next agent");
            true
        })),
        ("switcher key", Box::new(|_, window, _| {
            let Some(row) = window.get_switcher_rows().iter().find(|r| r.label == "Next agent") else { return false };
            check(row.key == "Ctrl+J", &format!("the switcher shows the user's key: {:?}", row.key));
            headless::press(Key::Escape);
            true
        })),
        ("larger", Box::new(|_, window, elapsed| {
            if window.get_switcher_open() || elapsed < Duration::from_millis(200) {
                return false;
            }
            // Ctrl+= zooms the chat; the window's scale is Ctrl+Alt+PageUp.
            headless::press_with(&[Key::Control, Key::Alt], Key::PageUp);
            true
        })),
        ("scaled", Box::new(|app, window, _| {
            let scale = window.window().scale_factor();
            if (scale - 1.2).abs() > 0.01 {
                return false;
            }
            check(app.engine.borrow().settings().get("appearance/uiScale").and_then(|v| v.as_f64()) == Some(1.2), "Ctrl+Alt+PageUp scales the interface up a step, and keeps it");
            headless::press_with(&[Key::Control, Key::Alt], "0");
            true
        })),
        ("reset", Box::new(|_, window, _| {
            if (window.window().scale_factor() - 1.15).abs() > 0.01 {
                return false;
            }
            check(true, "Ctrl+Alt+0 resets it to the Qt app's 1.15");
            true
        })),
    ];
    run_stages(stages);
}

/// The keymap check's second pass: the same settings, a new app.
pub(super) fn keymap_restart_check() {
    use slint::platform::Key;
    let first = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let (first2, first3) = (first.clone(), first.clone());
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(move |app, _window, _| {
            let engine = app.engine.borrow();
            let open = engine.conversation(engine.selected_session()).is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            let saved = engine.settings().get("keymap/bindings").cloned().unwrap_or_default();
            check(saved["next-agent"]["main"]["add"] == serde_json::json!(["Ctrl+J", "Right Right"]), &format!("the bindings survive a restart: {saved}"));
            *first.borrow_mut() = engine.selected_session().to_owned();
            drop(engine);
            headless::press_with(&[Key::Control], "j");
            true
        })),
        ("ctrl+j", Box::new(move |app, _window, _| {
            if app.engine.borrow().selected_session() == first2.borrow().as_str() {
                return false;
            }
            check(true, "Ctrl+J goes to the next agent after a restart");
            headless::press(Key::Escape);
            true
        })),
        ("chat", Box::new(|_, window, _| {
            if window.get_keyboard_mode() != "CHAT" {
                return false;
            }
            headless::press(Key::RightArrow);
            headless::press(Key::RightArrow);
            true
        })),
        ("right right", Box::new(move |app, _window, _| {
            if app.engine.borrow().selected_session() != first3.borrow().as_str() {
                return false;
            }
            check(true, "and Right Right back again");
            true
        })),
    ];
    run_stages(stages);
}
