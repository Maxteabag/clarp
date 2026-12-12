use super::*;

/// `--check composer --out DIR`: drafts belong to their chat, a file is
/// attached (Ctrl+Shift+O, `CLARP_TEST_ATTACH_FILE`), uploaded and removed,
/// the queue and quota notices show, Ctrl+Enter queues the text with the
/// attachment's path, and Escape hands the keyboard to the transcript.
pub(super) fn composer_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    let stages: Vec<Stage> = vec![
        ("rachel open", Box::new(|app, _window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.loading() && !c.rows().is_empty());
            if !open {
                return false;
            }
            app_now().focus_composer();
            headless::type_text("draft one");
            true
        })),
        ("typed", Box::new(|app, window, _| {
            if app_now().active_draft() != "draft one" {
                return false;
            }
            check(report().composer_focused, "the composer has the keyboard");
            check(app.engine.borrow().draft("rachel") == "draft one", "typing keeps the chat's draft");
            window.invoke_chat_chosen("mike".into());
            true
        })),
        ("other chat", Box::new(|app, window, _| {
            if app.engine.borrow().selected_session() != "mike" {
                return false;
            }
            check(app_now().active_draft().is_empty(), "another chat has its own (empty) draft");
            window.invoke_chat_chosen("rachel".into());
            true
        })),
        ("back", Box::new(|_, _window, _| {
            if app_now().active_draft() != "draft one" {
                return false;
            }
            check(true, "returning restores the chat's draft");
            app_now().focus_composer();
            headless::press_with(&[Key::Control, Key::Shift], "O");
            true
        })),
        ("uploading", Box::new(|_, _window, _| {
            if view().attachments.row_count() == 0 {
                return false;
            }
            let chip = view().attachments.row_data(0).expect("chip");
            check(chip.name == "photo.png", &format!("Ctrl+Shift+O attaches the file: {} ({})", chip.name, chip.status));
            check(chip.thumbnail.size().width > 0, "an image shows its thumbnail");
            true
        })),
        ("uploaded", Box::new(|_, window, _| {
            let ready = view().attachments.row_data(0).is_some_and(|c| c.status == "ready");
            if !ready || !view().can_send {
                return false;
            }
            check(true, "the upload finishes and the message can be sent");
            let id = view().attachments.row_data(0).expect("chip").id;
            window.invoke_remove_attachment(app_now().active_id(), id);
            true
        })),
        ("removed", Box::new(|_, window, _| {
            if view().attachments.row_count() != 0 {
                return false;
            }
            check(true, "a chip's remove button drops the attachment");
            window.invoke_attach(app_now().active_id());
            let quota = serde_json::json!({"session": "rachel", "set": {"queued_turn_count": 2,
                "backend_quota": {"state": "exhausted", "provider_id": "claude", "reason": "rate_limited"}}});
            check(control("/__control/agent", &quota).is_ok(), "the Host reports a queue and an exhausted quota");
            true
        })),
        ("notices", Box::new(move |_, _window, elapsed| {
            let ready = view().attachments.row_data(0).is_some_and(|c| c.status == "ready");
            if !ready || view().queued != 2 || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(view().quota_notice.starts_with("Claude is out of quota"), &format!("the quota notice shows: {:?}", view().quota_notice));
            shot(&out2, "composer-01-notices");
            app_now().focus_composer();
            headless::press_with(&[Key::Control], Key::Return);
            true
        })),
        ("queued", Box::new(|app, _window, _| {
            let Some(send) = sends().pop() else { return false };
            check(
                send["body"]["text"] == "draft one /srv/uploads/photo.png" && send["body"]["queue_if_busy"] == true,
                &format!("Ctrl+Enter queues the text with the attachment's path: {}", send["body"]),
            );
            check(app_now().active_draft().is_empty() && view().attachments.row_count() == 0, "sending clears the draft and the chips");
            check(app.engine.borrow().draft("rachel").is_empty(), "and the saved draft");
            true
        })),
        ("working", Box::new(|app, _window, _| {
            let state = app.engine.borrow().roster().find("rachel").map(|a| a.latest_state.clone()).unwrap_or_default();
            if state != "thinking" {
                return false;
            }
            headless::press(Key::Escape);
            true
        })),
        ("left", Box::new(|_, _window, elapsed| {
            if !report().transcript_focused || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(posts("/stop").is_empty(), "Escape in the composer only leaves it, even while the agent works");
            headless::press(Key::Escape);
            true
        })),
        ("escape-never-stops", Box::new(|_, _window, elapsed| {
            if elapsed < Duration::from_millis(200) {
                return false;
            }
            check(
                posts("/stop").is_empty() && report().transcript_focused,
                "Escape in the conversation never stops a working agent",
            );
            headless::press_with(&[Key::Control], ".");
            true
        })),
        ("stopped", Box::new(|_, _window, _| {
            if posts("/stop").is_empty() {
                return false;
            }
            check(report().transcript_focused, "explicit Ctrl+. stops the working agent");
            // Back to the composer for the idle Escape below.
            headless::press("i");
            let now = chrono::Utc::now().timestamp_millis();
            let idle = serde_json::json!({"type": "agent-state", "session": "rachel", "kind": "idle", "ts": now});
            check(control("/__control/event", &idle).is_ok(), "the agent goes idle");
            true
        })),
        ("idle", Box::new(|app, _window, _| {
            let state = app.engine.borrow().roster().find("rachel").map(|a| a.latest_state.clone()).unwrap_or_default();
            if state != "idle" {
                return false;
            }
            headless::press(Key::Escape);
            true
        })),
        ("escape", Box::new(|_, _window, elapsed| {
            if elapsed < Duration::from_millis(200) {
                return false;
            }
            check(report().transcript_focused && !report().composer_focused, "Escape hands the keyboard to the transcript");
            // The "clipboard" holds an image: Ctrl+V in the composer attaches it.
            let clipboard = std::env::var_os("CLARP_TEST_CLIPBOARD").expect("check.sh sets the clipboard file");
            let image = std::fs::read(std::env::var_os("CLARP_TEST_ATTACH_FILE").expect("check.sh sets the photo")).expect("the photo");
            std::fs::write(clipboard, image).expect("the clipboard file");
            app_now().focus_composer();
            true
        })),
        ("paste", Box::new(|_, _window, _| {
            if !report().composer_focused {
                return false;
            }
            headless::press_with(&[Key::Control], "v");
            true
        })),
        ("pasted", Box::new(|_, _window, _| {
            let chip = view().attachments.row_data(0);
            let Some(chip) = chip.filter(|c| c.status == "ready") else { return false };
            check(chip.name.ends_with(".png") && app_now().active_draft().is_empty(), &format!("Ctrl+V with an image copied attaches it without typing: {}", chip.name));
            headless::press_with(&[Key::Control], "e");
            true
        })),
        ("explorer", Box::new(|_, window, _| {
            if !window.get_sidebar_focused() {
                return false;
            }
            check(true, "Ctrl+E goes from the composer straight to the explorer");
            headless::press_with(&[Key::Control], "h");
            true
        })),
        ("chat", Box::new(|_, window, _| {
            if !report().transcript_focused {
                return false;
            }
            check(window.get_keyboard_mode() == "CHAT", "and Ctrl+H to the chat");
            headless::press_with(&[Key::Control], "r");
            true
        })),
        ("recent", Box::new(|_, window, _| {
            if !window.get_switcher_open() || window.get_switcher_rows().row_count() == 0 {
                return false;
            }
            let first = window.get_switcher_rows().row_data(0).map(|r| r.label.to_string()).unwrap_or_default();
            check(first == "Mike", &format!("Ctrl+R lists the recent agents, the one before this chat first: {first}"));
            headless::press(Key::Return);
            true
        })),
        ("back", Box::new(|app, _window, _| {
            if app.engine.borrow().selected_session() != "mike" {
                return false;
            }
            check(true, "and Enter goes back to it");
            true
        })),
    ];
    run_stages(stages);
}

/// `--check panes --out DIR`: splitting, a draft shared by panes on one
/// chat, moving between panes, the sidebar's J/K/Enter, zoom, close, and
/// the shortcut bar following the keyboard. Keys go through the keyboard
/// map exactly as typed.
pub(super) fn panes_check(out: String) {
    use slint::platform::Key;
    let out2 = out.clone();
    fn drafts() -> Vec<(String, String, String)> {
        app_now().pane_drafts()
    }
    let stages: Vec<Stage> = vec![
        ("rachel open", Box::new(|app, window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.loading() && !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            check(window.get_keyboard_mode() == "INSERT", &format!("the shortcut bar says INSERT in the composer: {}", window.get_keyboard_mode()));
            headless::press_with(&[Key::Control, Key::Alt], "v");
            true
        })),
        ("split", Box::new(move |app, _window, _| {
            if app.engine.borrow().panes().pane_count() != 2 || !report().composer_focused {
                return false;
            }
            let panes = drafts();
            check(panes.iter().all(|(_, session, _)| session == "rachel"), "Ctrl+Alt+V splits the chat into a second pane");
            check(app.engine.borrow().panes().active_pane_id() == panes[1].0, &format!("the new pane is active, its composer focused: {} of {panes:?}", app.engine.borrow().panes().active_pane_id()));
            headless::type_text("shared");
            true
        })),
        ("shared draft", Box::new(|_, window, _| {
            let panes = drafts();
            if panes.iter().any(|(_, _, draft)| draft != "shared") {
                return false;
            }
            check(true, "typing in one pane shows the draft in the other pane on that chat");
            window.invoke_chat_chosen("mike".into());
            true
        })),
        ("two chats", Box::new(move |app, _window, elapsed| {
            let panes = drafts();
            let loaded = app.engine.borrow().conversation("mike").is_some_and(|c| !c.rows().is_empty());
            if panes.get(1).is_none_or(|p| p.1 != "mike") || !loaded || elapsed < Duration::from_millis(600) {
                return false;
            }
            check(panes[0].1 == "rachel", "choosing a chat opens it in the active pane only");
            check(panes[1].2.is_empty(), "the other chat has its own draft");
            shot(&out2, "panes-01-split");
            headless::press_with(&[Key::Control, Key::Alt], Key::LeftArrow);
            true
        })),
        ("moved left", Box::new(|app, _window, _| {
            if app.engine.borrow().selected_session() != "rachel" {
                return false;
            }
            check(app.engine.borrow().panes().active_pane_id() == drafts()[0].0, "Ctrl+Alt+Left moves to the left pane and selects its chat");
            headless::press(Key::Escape);
            true
        })),
        ("navigating", Box::new(|_, window, _| {
            if !report().transcript_focused {
                return false;
            }
            check(window.get_keyboard_mode() == "CHAT", &format!("Escape leaves the composer for the conversation: {}", window.get_keyboard_mode()));
            headless::press("e");
            true
        })),
        ("sidebar", Box::new(|_, window, _| {
            if !window.get_sidebar_focused() {
                return false;
            }
            check(window.get_keyboard_mode() == "EXPLORER" && window.get_sidebar_cursor() == "rachel", "E moves to the explorer, on the open chat");
            headless::press("j");
            true
        })),
        ("cursor", Box::new(|_, window, _| {
            if window.get_sidebar_cursor() == "rachel" {
                return false;
            }
            check(window.get_sidebar_cursor() == "mike", &format!("J moves the cursor down: {}", window.get_sidebar_cursor()));
            headless::press(Key::Return);
            true
        })),
        ("opened", Box::new(|app, _window, _| {
            if app.engine.borrow().selected_session() != "mike" || !report().composer_focused {
                return false;
            }
            check(drafts()[0].1 == "mike", "Enter opens the chat in the active pane, ready to type");
            headless::press_with(&[Key::Control, Key::Alt], "z");
            true
        })),
        ("zoomed", Box::new(|app, _window, _| {
            if app.engine.borrow().panes().zoomed_pane_id().is_empty() {
                return false;
            }
            let shown = view();
            check(shown.shown && shown.width == 1.0, "Ctrl+Alt+Z zooms the active pane to the whole workspace");
            headless::press_with(&[Key::Control, Key::Alt], "z");
            true
        })),
        ("unzoomed", Box::new(|app, _window, _| {
            if !app.engine.borrow().panes().zoomed_pane_id().is_empty() {
                return false;
            }
            headless::press_with(&[Key::Control, Key::Alt], "x");
            true
        })),
        ("closed", Box::new(|app, window, _| {
            if app.engine.borrow().panes().pane_count() != 1 {
                return false;
            }
            check(true, "Ctrl+Alt+X closes the active pane");
            check(!window.get_shortcuts_visible(), "the shortcut bar is hidden by default in Standard mode");
            headless::press_with(&[Key::Control, Key::Shift], "K");
            true
        })),
        ("bar toggled", Box::new(|_, window, _| {
            if !window.get_shortcuts_visible() {
                return false;
            }
            check(true, "Ctrl+Shift+K shows the shortcut bar");
            headless::press_with(&[Key::Control, Key::Shift], "K");
            true
        })),
        ("bar hidden", Box::new(|_, window, _| {
            if window.get_shortcuts_visible() {
                return false;
            }
            check(true, "Ctrl+Shift+K hides the shortcut bar again");
            headless::press_with(&[Key::Control, Key::Alt], "s");
            true
        })),
        ("split down", Box::new(|app, window, _| {
            if app.engine.borrow().panes().pane_count() != 2 || window.get_splits().row_count() != 1 {
                return false;
            }
            let split = window.get_splits().row_data(0).expect("split");
            check(!split.vertical && (split.ratio - 0.5).abs() < 0.01, "Ctrl+Alt+S splits down, half and half");
            window.invoke_resize_split(split.id, 0.3);
            true
        })),
        ("resized", Box::new(|_, window, _| {
            let ratio = window.get_splits().row_data(0).map(|s| s.ratio).unwrap_or(0.0);
            if (ratio - 0.3).abs() > 0.01 {
                return false;
            }
            check((view().height - 0.7).abs() < 0.01 || (view().height - 0.3).abs() < 0.01, "dragging the split resizes the panes");
            check(window.get_workspace_bar(), "the workspace bar shows by default, as in the Qt app");
            window.invoke_create_workspace();
            true
        })),
        ("second workspace", Box::new(|app, window, _| {
            if window.get_workspaces().row_count() != 2 {
                return false;
            }
            let active = window.get_workspaces().iter().find(|w| w.active).map(|w| w.name.to_string()).unwrap_or_default();
            check(active == "Workspace 2", &format!("a new workspace gets a tab and opens: {active}"));
            check(app.engine.borrow().panes().pane_count() == 1, "with a single pane");
            headless::press_with(&[Key::Control, Key::Alt], "w");
            true
        })),
        ("back", Box::new(|app, window, _| {
            let active = window.get_workspaces().iter().find(|w| w.active).map(|w| w.name.to_string()).unwrap_or_default();
            if active != "Main" {
                return false;
            }
            check(app.engine.borrow().panes().pane_count() == 2, "Ctrl+Alt+W returns to the first workspace and its two panes");
            true
        })),
    ];
    run_stages(stages);
}
