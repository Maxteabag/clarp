use super::*;

/// `--check lifecycle --out DIR`: Relaunch (profile or overview) opens the
/// Start dialog replacing the agent; it relaunches fresh, and forks a past
/// conversation of the same folder.
pub(super) fn lifecycle_check(out: String) {
    use crate::StartAgent;
    let out2 = out.clone();
    let catalog = serde_json::json!({"providers": {
        "codex": {"label": "Codex", "sort_index": 1, "supports_resume": true, "supports_fork": true, "models": [{"id": "gpt-5", "label": "GPT-5"}]},
    }});
    fn created() -> Vec<serde_json::Value> {
        posts("/agents").into_iter().map(|r| r["body"].clone()).collect()
    }
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(move |app, _window, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(control("/__control/catalog", &catalog).is_ok(), "the Host's Codex can resume and fork");
            app.engine.borrow_mut().reconnect();
            crate::pump();
            true
        })),
        ("relaunch", Box::new(|app, window, _| {
            if app.engine.borrow().connection_state() != "live" || !app.engine.borrow().backend_supports_fork("codex") {
                return false;
            }
            app.engine.borrow_mut().select("mike");
            crate::pump();
            check(crate::commands::run(&app_now(), window, "relaunch-agent"), "Relaunch runs");
            true
        })),
        ("start dialog", Box::new(move |_, window, elapsed| {
            let start = window.global::<StartAgent>();
            if window.get_overlay() != "start-agent" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(start.get_relaunch() && start.get_name() == "Mike", &format!("Relaunch opens the Start dialog for Mike: {}", start.get_name()));
            check(start.get_can_fork(), "Codex offers fork");
            start.set_workspace("/tmp".into());
            start.invoke_workspace_edited("/tmp".into());
            shot(&out2, "lifecycle-01-relaunch");
            start.invoke_start();
            true
        })),
        ("fresh", Box::new(|_, _window, _| {
            let Some(body) = created().pop() else { return false };
            check(body["replace_sid"] == "mike" && body.get("fork_session_id").is_none(), &format!("it relaunches Mike fresh, replacing the old session: {body}"));
            check(crate::commands::run(&app_now(), &crate::window().expect("window"), "relaunch-agent"), "Relaunch again");
            true
        })),
        ("fork mode", Box::new(|_, window, elapsed| {
            let start = window.global::<StartAgent>();
            if window.get_overlay() != "start-agent" || elapsed < Duration::from_millis(200) {
                return false;
            }
            start.set_workspace("/tmp".into());
            start.invoke_workspace_edited("/tmp".into());
            start.invoke_mode_chosen("fork".into());
            true
        })),
        ("past sessions", Box::new(|_, window, _| {
            let start = window.global::<StartAgent>();
            if start.get_past_sessions().row_count() == 0 {
                return false;
            }
            start.invoke_past_chosen(0);
            start.invoke_start();
            true
        })),
        ("forked", Box::new(|_, _window, _| {
            let bodies = created();
            let Some(body) = bodies.iter().find(|b| b.get("fork_session_id").is_some()) else { return false };
            check(body["fork_session_id"] == "old-1" && body["replace_sid"].as_str().is_some_and(|s| s.starts_with("mike")), &format!("fork starts from the chosen past conversation: {body}"));
            crate::commands::run(&app_now(), &crate::window().expect("window"), "relaunch-agent");
            true
        })),
        ("resume mode", Box::new(|_, window, elapsed| {
            let start = window.global::<StartAgent>();
            if window.get_overlay() != "start-agent" || elapsed < Duration::from_millis(200) {
                return false;
            }
            start.set_workspace("/tmp".into());
            start.invoke_workspace_edited("/tmp".into());
            start.invoke_mode_chosen("resume".into());
            true
        })),
        ("resume past", Box::new(|_, window, _| {
            let start = window.global::<StartAgent>();
            if start.get_past_sessions().row_count() == 0 {
                return false;
            }
            start.invoke_past_chosen(0);
            start.invoke_start();
            true
        })),
        ("resumed", Box::new(|_, _window, _| {
            let Some(body) = created().into_iter().find(|b| b.get("resume_session_id").is_some()) else { return false };
            check(body["resume_session_id"] == "old-1", &format!("resume reopens the chosen past conversation: {body}"));
            true
        })),
    ];
    run_stages(stages);
}

/// `--check narration --out DIR`: with plain-English tools on, an open tool
/// call shows the Host's explanation in place of the raw call.
pub(super) fn narration_check(out: String) {
    let out2 = out.clone();
    let turns = serde_json::json!({"session": "rachel", "turns": [
        {"id": "n1", "role": "user", "text": "List the files"},
        {"id": "n2", "role": "assistant", "text": "Here they are.",
         "tools": [{"id": "call-1", "name": "Bash", "summary": "ls the project", "command": "ls", "status": "completed"}]},
    ]});
    let stages: Vec<Stage> = vec![
        ("live", Box::new(move |app, window, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(control("/__control/turns", &turns).is_ok(), "the Host has a reply with a tool call");
            check(crate::commands::run(&app_now(), window, "tool-narration"), "plain-English tools switch on");
            check(crate::commands::run(&app_now(), window, "setting:detail:3"), "at Plain English");
            true
        })),
        ("folded", Box::new(|_, window, _| {
            let Some(row) = rows(window).into_iter().find(|r| r.id == "n2") else { return false };
            window.invoke_toggle_activity(app_now().active_id(), row.id, row.group_id);
            true
        })),
        ("explained", Box::new(move |app, window, _| {
            let Some(row) = rows(window).into_iter().find(|r| r.id == "n2" && r.expanded) else { return false };
            let Some(tool) = row.tools.row_data(0) else { return false };
            if tool.explanation.is_empty() {
                return false;
            }
            check(tool.narrated && tool.explanation == "Explained: ls the project", &format!("the call is explained in plain English: {:?}", tool.explanation));
            check(app.engine.borrow().settings().integer("experiments/toolDetailLevel", 0) == 3, "the level is kept");
            shot(&out2, "narration-01");
            // A message's copy button puts its text on the clipboard.
            window.invoke_copy_message(app_now().active_id(), "n2".into());
            let copied = std::env::var_os("CLARP_TEST_CLIPBOARD").and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
            check(copied == "Here they are.", &format!("the copy button copies the message: {copied:?}"));
            true
        })),
    ];
    run_stages(stages);
}

/// `--check select-text --out DIR`: a message's select icon opens it as
/// plain text, Escape closes that, the command shows the whole chat under
/// who wrote each message, and Copy all copies it.
pub(super) fn select_text_check(out: String) {
    let turns = serde_json::json!({"session": "rachel", "turns": [
        {"id": "s1", "role": "user", "text": "Show me the plan"},
        {"id": "s2", "role": "assistant", "text": "Step one, then step two."},
    ]});
    let stages: Vec<Stage> = vec![
        ("live", Box::new(move |app, _window, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(control("/__control/turns", &turns).is_ok(), "the Host has a short chat");
            true
        })),
        ("loaded", Box::new(|_, window, _| {
            if !rows(window).iter().any(|r| r.id == "s2") {
                return false;
            }
            window.invoke_select_message(app_now().active_id(), "s2".into());
            true
        })),
        ("message", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "select-text" || elapsed < Duration::from_millis(200) {
                return false;
            }
            let body = window.global::<crate::DialogsBridge>().get_select_body().to_string();
            check(body.contains("Show me the plan") && body.contains("Step one, then step two."), &format!("a message's select icon opens the whole chat, so a selection can reach the others: {body:?}"));
            let (from, to) = (window.global::<crate::DialogsBridge>().get_select_from() as usize, window.global::<crate::DialogsBridge>().get_select_to() as usize);
            check(body.get(from..to) == Some("Step one, then step two."), &format!("with that message selected: {:?}", body.get(from..to)));
            check(window.global::<crate::DialogsBridge>().get_select_title().starts_with("Select text"), "under a Select text title");
            shot(&out, "select-text-01");
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("closed", Box::new(|_, window, _| {
            if !window.get_overlay().is_empty() {
                return false;
            }
            check(true, "Escape closes it");
            check(crate::commands::run(&app_now(), window, "select-text"), "the Select text command runs");
            true
        })),
        ("whole chat", Box::new(|_, window, _| {
            if window.get_overlay() != "select-text" {
                return false;
            }
            let body = window.global::<crate::DialogsBridge>().get_select_body().to_string();
            check(body.contains("You:\nShow me the plan") && body.contains("Step one, then step two."), &format!("the whole chat, each message under who wrote it: {body:?}"));
            check(window.global::<crate::DialogsBridge>().get_select_from() as usize == body.len() && window.global::<crate::DialogsBridge>().get_select_to() as usize == body.len(), "the caret at the latest, nothing selected");
            window.global::<crate::DialogsBridge>().invoke_select_copy_all();
            let copied = std::env::var_os("CLARP_TEST_CLIPBOARD").and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default();
            check(copied == body, &format!("Copy all copies all of it: {copied:?}"));
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("done", Box::new(|_, window, _| {
            if !window.get_overlay().is_empty() {
                return false;
            }
            check(true, "and Escape closes the whole-chat page too");
            true
        })),
    ];
    run_stages(stages);
}

thread_local! {
    static PREVIEW_FROM: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static FROZEN_ORDER: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `--check sidebar --out DIR`: search and the Unread scope filter the
/// chats, finished helpers fold under their parent, an archived agent is
/// restored, and the pane header says what the agent runs. A working
/// agent's row shows its turn's running time instead of the last message's
/// time, ticking, and the last message's time again once idle (#354).
/// With the pointer over the list an older chat's news updates its row in
/// place, and the chat moves to the top once the pointer leaves (#826).
pub(super) fn sidebar_check(out: String) {
    use slint::platform::Key;
    let out1 = out.clone();
    let out2 = out.clone();
    let out3 = out.clone();
    let out4 = out.clone();
    let out5 = out.clone();
    let out6 = out.clone();
    let out7 = out.clone();
    let out8 = out.clone();
    let (out9, out10, out11) = (out.clone(), out.clone(), out.clone());
    // `session` gets activity newer than every chat in `order`.
    fn news(app: &crate::App, order: &[String], session: &str, text: &str) {
        let newest = order.iter().filter_map(|s| app.engine.borrow().roster().find(s).map(|a| a.last_activity)).max().unwrap_or(0);
        let news = serde_json::json!({"session": session, "set": {"last_activity": newest + 1000, "last_message": text}});
        check(control("/__control/agent", &news).is_ok(), &format!("{session} gets newer activity than the chat above it"));
    }
    fn previewing(window: &crate::AppWindow, session: &str, text: &str) -> bool {
        window.get_chats().iter().any(|r| r.session == session && r.preview.contains(text))
    }
    fn names(window: &crate::AppWindow) -> Vec<String> {
        window.get_chats().iter().map(|r| r.name.to_string()).collect()
    }
    fn sessions(window: &crate::AppWindow) -> Vec<String> {
        window.get_chats().iter().map(|r| r.session.to_string()).collect()
    }
    let stages: Vec<Stage> = vec![
        ("live", Box::new(|app, window, _| {
            if app.engine.borrow().conversation("rachel").is_none_or(|c| c.rows().is_empty()) || names(window).len() != 2 {
                return false;
            }
            // The agent-to-agent rooms' row counts the rooms, never a 0
            // above the chats (#846).
            let rooms = {
                use i_slint_backend_testing::ElementQuery;
                ElementQuery::from_root(window).match_predicate(|e| e.accessible_id().is_some_and(|a| a == "list-rooms")).find_first().and_then(|e| e.accessible_label()).map(|l| l.to_string()).unwrap_or_default()
            };
            check(window.get_rooms().row_count() > 0 || rooms == "Agent conversations, none yet", &format!("with no agent conversations their row shows no 0: {rooms:?}"));
            // Mike's turn started 65 s ago by the Host's clock.
            let started = chrono::Utc::now().timestamp_millis() - 65_000;
            let busy = serde_json::json!({"session": "mike", "set": {"busy": true, "latest_state": "thinking", "status_text": "Thinking", "turn_started_at": started}});
            check(control("/__control/agent", &busy).is_ok(), "Mike starts a turn");
            true
        })),
        ("turn timer", Box::new(move |_, window, _| {
            let Some(mike) = window.get_chats().iter().find(|r| r.session == "mike") else { return false };
            let stamp = mike.stamp.to_string();
            // "working 1m 05s": the row says it is a running time.
            let Some(time) = stamp.strip_prefix("working ").filter(|t| t.starts_with("1m ")) else { return false };
            if !mike.busy {
                return false;
            }
            let shape = time.len() == 6 && time.ends_with('s') && time[3..5].chars().all(|c| c.is_ascii_digit());
            check(shape, &format!("a working row shows its turn's running time where the last message's time was: {stamp}"));
            check(mike.activity == "Thinking", &format!("the status text stays as it is: {}", mike.activity));
            TURN_STAMP.with(|t| *t.borrow_mut() = stamp);
            shot(&out1, "sidebar-00-turn-timer");
            true
        })),
        ("turn ticks", Box::new(|_, window, elapsed| {
            let Some(mike) = window.get_chats().iter().find(|r| r.session == "mike") else { return false };
            let first = TURN_STAMP.with(|t| t.borrow().clone());
            if mike.stamp == first.as_str() && elapsed < Duration::from_secs(4) {
                return false;
            }
            check(mike.stamp != first.as_str(), &format!("the timer ticks by itself: {first} then {}", mike.stamp));
            let idle = serde_json::json!({"session": "mike", "set": {"busy": false, "latest_state": "idle", "status_text": "", "turn_started_at": 0}});
            check(control("/__control/agent", &idle).is_ok(), "Mike's turn ends");
            true
        })),
        ("turn over", Box::new(|app, window, _| {
            let Some(mike) = window.get_chats().iter().find(|r| r.session == "mike") else { return false };
            if mike.busy {
                return false;
            }
            let last = app.engine.borrow().roster().find("mike").map_or(0, |a| a.last_activity);
            let expected = crate::view::stamp(last);
            check(mike.stamp == expected.as_str(), &format!("idle again, the row shows the last message's time: {} (expected {expected})", mike.stamp));
            window.invoke_focus_search();
            true
        })),
        ("search", Box::new(|_, window, _| {
            if !window.get_search_focused() {
                return false;
            }
            headless::type_text("mik");
            true
        })),
        ("filtered", Box::new(|_, window, _| {
            if names(window) != ["Mike"] {
                return false;
            }
            check(window.get_keyboard_mode() == "SEARCH", "typing in the search filters the chats to Mike");
            for _ in 0..3 {
                headless::press(Key::Backspace);
            }
            true
        })),
        ("cleared", Box::new(|_, window, _| {
            if names(window).len() != 2 {
                return false;
            }
            let event = serde_json::json!({"type": "user-notification", "session": "mike", "persona": "Mike", "preview": "news"});
            check(control("/__control/event", &event).is_ok(), "Mike has news");
            true
        })),
        ("unread", Box::new(|_, window, _| {
            if !window.get_chats().iter().any(|r| r.session == "mike" && r.unread) {
                return false;
            }
            window.invoke_choose_scope("unread".into());
            true
        })),
        ("unread only", Box::new(|_, window, _| {
            if names(window) != ["Mike"] {
                return false;
            }
            check(true, "Unread shows only the chats with news");
            window.invoke_choose_scope("all".into());
            let helper = serde_json::json!({"session": "mike", "set": {"role": "helper", "parent_agent_id": "a1", "helper_state": "working"}});
            check(control("/__control/agent", &helper).is_ok(), "Mike becomes Rachel's sub-agent");
            true
        })),
        ("sub-agent folded", Box::new(|_, window, _| {
            let Some(rachel) = window.get_chats().iter().find(|r| r.session == "rachel") else { return false };
            if rachel.fold_count != 1 || names(window) != ["Rachel"] {
                return false;
            }
            check(rachel.folded, "a sub-agent starts folded under its chat (\"1 sub-agent\")");
            if let Some(app) = crate::app() {
                crate::commands::run(&app, window, "focus-sidebar");
            }
            window.set_sidebar_cursor("rachel".into());
            headless::press("l");
            true
        })),
        ("sub-agent unfolded", Box::new(|_, window, _| {
            if names(window).len() != 2 {
                return false;
            }
            check(true, "L on the chat unfolds its sub-agent");
            window.set_sidebar_cursor("mike".into());
            headless::press(Key::LeftArrow);
            true
        })),
        ("folded from the sub-agent", Box::new(|_, window, _| {
            if names(window) != ["Rachel"] {
                return false;
            }
            check(window.get_sidebar_cursor() == "rachel", "Left on a sub-agent folds its chat and moves the cursor up to it");
            headless::press(Key::RightArrow);
            let done = serde_json::json!({"session": "mike", "set": {"helper_state": "done"}});
            check(control("/__control/agent", &done).is_ok(), "Mike finishes");
            true
        })),
        ("folded", Box::new(move |_, window, _| {
            let Some(rachel) = window.get_chats().iter().find(|r| r.session == "rachel") else { return false };
            if rachel.done_count != 1 || names(window) != ["Rachel"] {
                return false;
            }
            check(!rachel.done_expanded, "a finished helper folds under its parent as \"1 helper done\"");
            shot(&out2, "sidebar-01-helpers");
            window.invoke_done_helpers_toggled(rachel.done_parent);
            true
        })),
        ("unfolded", Box::new(|_, window, _| {
            if names(window).len() != 2 {
                return false;
            }
            check(true, "the line unfolds the helper");
            let back = serde_json::json!({"session": "mike", "set": {"role": "agent", "parent_agent_id": "", "helper_state": "", "archived_at": 1790000000}});
            check(control("/__control/agent", &back).is_ok(), "Mike is archived");
            true
        })),
        ("archived", Box::new(|_, window, _| {
            if window.get_archived().row_count() != 1 || names(window) != ["Rachel"] {
                return false;
            }
            window.invoke_show_archive(true);
            let row = window.get_archived().row_data(0).expect("archived row");
            check(row.archived && row.name == "Mike", "an archived agent leaves the chats for the archive");
            window.invoke_restore_agent(row.session);
            true
        })),
        ("restored", Box::new(|_, window, _| {
            if window.get_archived().row_count() != 0 || names(window).len() != 2 {
                return false;
            }
            check(posts("/agent-archive").last().is_some_and(|r| r["body"]["archived"] == false), "Restore brings it back");
            window.invoke_show_archive(false);
            let runtime = serde_json::json!({"session": "rachel", "set": {"model": "", "effort": "", "status_text": "Reading the docs"}});
            check(control("/__control/agent", &runtime).is_ok(), "Rachel reports a status and no model");
            true
        })),
        ("header", Box::new(|_, window, _| {
            let pane = view();
            if pane.status != "Reading the docs" {
                return false;
            }
            check(pane.model.is_empty() && pane.effort.is_empty(), "the header then says the model is not reported and the effort is the default");
            if let Some(app) = crate::app() {
                crate::commands::run(&app, window, "toggle-compact");
            }
            true
        })),
        ("compact", Box::new(move |_, window, elapsed| {
            if !window.get_explorer_compact() || elapsed < Duration::from_millis(300) {
                return false;
            }
            let width = window.get_explorer_compact_width();
            check(width < 320.0 && width >= 120.0, &format!("the compact explorer narrows to an average row: {width}px"));
            check(compact_marks().is_empty(), "nothing runs, so no compact row shows a work mark");
            WIDTH_BEFORE.with(|w| w.set(width));
            QUEUED_BEFORE.with(|q| q.set(window.get_chats().iter().any(|c| c.queue > 0)));
            shot(&out3, "sidebar-02-compact");
            // Rachel runs Mike as a helper (its mirror job too) and two processes.
            let helper = serde_json::json!({"session": "mike", "set": {"role": "helper", "parent_agent_id": "a1", "helper_state": "working"}});
            let job = |id: &str, kind: &str, title: &str| serde_json::json!({"job_id": id, "agent_id": "a1", "session": "rachel", "status": "running", "kind": kind, "title": title});
            let jobs = serde_json::json!({"jobs": [job("w1", "watch", "Watch the build"), job("w2", "watch", "Tail the logs"), job("h1", "sub-agent", "Mike")],
                "event": {"type": "background-job-updated", "job": job("w1", "watch", "Watch the build")}});
            let sent = control("/__control/agent", &helper).and_then(|()| control("/__control/jobs", &jobs));
            check(sent.is_ok(), &format!("Rachel starts a helper and two processes: {sent:?}"));
            true
        })),
        ("compact marks", Box::new(|_, window, elapsed| {
            let marks = compact_marks();
            let kinds: Vec<(&str, &str)> = marks.iter().map(|m| (m.0.as_str(), m.1.as_str())).collect();
            if kinds != [("compact-helpers", "1"), ("compact-processes", "2")] || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(true, "Rachel's compact row marks one running helper and two processes, each with its own icon and count");
            let row = explorer_row("Rachel").unwrap_or_default();
            let inside = |m: &Rect| m.0 >= row.0 && m.0 + m.2 <= row.0 + row.2 && m.1 >= row.1 && m.1 + m.3 <= row.1 + row.3;
            check(row.3 <= 40.0 && marks.iter().all(|m| inside(&m.2)), &format!("the marks fit inside the compact row {row:?}: {marks:?}"));
            // A helper leaves the Ctrl+J queue, which can take the last queue
            // number (and its badge) out of the compact width; the work marks
            // themselves add nothing.
            let queued = window.get_chats().iter().any(|c| c.queue > 0);
            let badge = (queued as i32 - QUEUED_BEFORE.with(Cell::get) as i32) as f32 * 22.0;
            let width = window.get_explorer_compact_width();
            check(width == width_before() + badge, &format!("the marks leave the compact explorer's width as it was: {width}px, before {}px, queue badge {badge:+}px", width_before()));
            let turning = spinners(true);
            check(turning.iter().any(|s| within(s, &marks[1].2)), &format!("the processes mark is a turning spinner, not an hourglass: {turning:?} in {:?}", marks[1].2));
            check(!turning.iter().chain(spinners(false).iter()).any(|s| within(s, &marks[0].2)), "the helpers mark keeps the agent glyph");
            let processes = marks[1].2;
            click_at(window, processes.0 + processes.2 / 2.0, processes.1 + processes.3 / 2.0);
            let titles: Vec<String> = window.global::<crate::ProcessesBridge>().get_jobs().iter().map(|j| j.title.to_string()).collect();
            check(window.get_overlay() == "processes" && titles.iter().any(|t| t == "Watch the build"),
                &format!("clicking a compact mark opens the process popover, as the full row's does: {titles:?}"));
            headless::press(Key::Escape);
            true
        })),
        ("compact popover closed", Box::new(|_, window, _| {
            window.get_overlay().is_empty()
        })),
        ("compact marks shot", Box::new(move |app, _, elapsed| {
            // Fonts and the theme settle before each shot.
            let theme = app.engine.borrow().reading_theme();
            if elapsed < Duration::from_millis(600) {
                return false;
            }
            match theme.as_str() {
                "paper" => {
                    check(!spinners(true).is_empty(), "the spinner turns in the light theme");
                    shot(&out5, "sidebar-02b-compact-work-light");
                    app.engine.borrow_mut().set_reading_theme("night");
                    crate::pump();
                    false
                }
                "night" if elapsed > Duration::from_millis(1200) => {
                    shot(&out5, "sidebar-02c-compact-work-dark");
                    check(compact_marks().len() == 2, "the marks stay in the light and the dark theme");
                    check(!spinners(true).is_empty(), "and the spinner turns in the dark theme too");
                    let done = serde_json::json!({"session": "mike", "set": {"helper_state": "done"}});
                    let sent = control("/__control/agent", &done).and_then(|()| control("/__control/jobs", &serde_json::json!({"jobs": [],
                        "event": {"type": "background-job-updated", "job": {"job_id": "w1", "agent_id": "a1", "status": "completed"}}})));
                    check(sent.is_ok(), &format!("the helper and the processes finish: {sent:?}"));
                    true
                }
                "night" => false,
                _ => {
                    THEME_BEFORE.with(|t| *t.borrow_mut() = theme);
                    app.engine.borrow_mut().set_reading_theme("paper");
                    crate::pump();
                    false
                }
            }
        })),
        ("compact marks gone", Box::new(|app, _, _| {
            if !compact_marks().is_empty() {
                return false;
            }
            check(true, "the marks go when the helper and the processes finish, though the finished helper stays listed under its open \"helpers done\" line");
            check(spinners(true).is_empty() && spinners(false).is_empty(), "and no spinner is left turning or standing once the processes finish");
            let back = serde_json::json!({"session": "mike", "set": {"role": "agent", "parent_agent_id": "", "helper_state": ""}});
            check(control("/__control/agent", &back).is_ok(), "Mike is a chat again");
            let theme = THEME_BEFORE.with(|t| t.borrow().clone());
            app.engine.borrow_mut().set_reading_theme(&theme);
            crate::pump();
            true
        })),
        ("compact rows back", Box::new(|_, window, _| {
            if names(window).len() != 2 {
                return false;
            }
            window.invoke_focus_search();
            true
        })),
        ("compact search", Box::new(move |_, window, elapsed| {
            if !window.get_search_focused() || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(true, "/ opens the search in the compact explorer");
            shot(&out4, "sidebar-03-compact-search");
            if let Some(app) = crate::app() {
                crate::commands::run(&app, window, "focus-sidebar");
                crate::commands::run(&app, window, "toggle-preview");
            }
            true
        })),
        ("preview on", Box::new(|app, window, _| {
            if !window.get_sidebar_focused() {
                return false;
            }
            let before = app.engine.borrow().selected_session().to_owned();
            headless::press(if window.get_sidebar_cursor() == "mike" { "k" } else { "j" });
            PREVIEW_FROM.with(|p| *p.borrow_mut() = before);
            true
        })),
        ("previewed", Box::new(|app, window, elapsed| {
            let before = PREVIEW_FROM.with(|p| p.borrow().clone());
            if app.engine.borrow().selected_session() == before || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(window.get_sidebar_focused() && !report().composer_focused, "live preview opens the chat under the cursor and leaves the keyboard in the explorer");
            true
        })),
        ("pointer moves over the list", Box::new(|app, window, _| {
            let names = names(window);
            let (Some(top), true) = (names.first(), names.len() == 2) else { return false };
            let Some(row) = explorer_row(top) else { return false };
            // The pointer alone holds the list: the keyboard goes to the composer.
            app.focus_composer();
            headless::pointer_move(row.0 + row.2 / 2.0, row.1 + row.3 / 2.0);
            FROZEN_ORDER.with(|o| *o.borrow_mut() = sessions(window));
            true
        })),
        ("pointer over the list", Box::new(|app, window, _| {
            if !window.get_sidebar_pointer_in_list() || window.get_sidebar_focused() {
                return false;
            }
            check(app.list_frozen.get(), "the pointer over the list holds its order");
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            news(app, &order, &order[1], "Fresh news while you look");
            true
        })),
        ("frozen", Box::new(move |_, window, elapsed| {
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            if !previewing(window, &order[1], "Fresh news while you look") || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(sessions(window) == order, &format!("while the pointer is over the list no row moves: {:?}, was {order:?}", sessions(window)));
            check(true, "and the lower row shows its new preview in place");
            shot(&out6, "sidebar-04-frozen-under-pointer");
            // Out of the list, over the chat.
            let (width, height, scale) = headless::size_from_env();
            headless::pointer_move(width as f32 / scale - 60.0, height as f32 / scale / 2.0);
            true
        })),
        ("caught up", Box::new(move |app, window, elapsed| {
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            if window.get_sidebar_pointer_in_list() || sessions(window).first() != Some(&order[1]) || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(!app.list_frozen.get(), "the pointer leaving the list lets its order go");
            check(sessions(window) == [order[1].clone(), order[0].clone()], &format!("and the chat with news moves to the top in one update: {:?}", sessions(window)));
            shot(&out7, "sidebar-05-caught-up");
            // Now the keyboard alone: J/K in the list, the pointer over the chat.
            if let Some(app) = crate::app() {
                crate::commands::run(&app, window, "focus-sidebar");
            }
            true
        })),
        ("keyboard in the list", Box::new(|app, window, _| {
            if !window.get_sidebar_focused() || window.get_sidebar_pointer_in_list() {
                return false;
            }
            check(app.list_frozen.get(), "the keyboard in the list holds its order too");
            let order = sessions(window);
            window.set_sidebar_cursor(order[0].clone().into());
            FROZEN_ORDER.with(|o| *o.borrow_mut() = order.clone());
            news(app, &order, &order[1], "News while you step through");
            true
        })),
        ("frozen under the keyboard", Box::new(|_, window, elapsed| {
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            if !previewing(window, &order[1], "News while you step through") || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(sessions(window) == order, &format!("while the list has the keyboard no row moves: {:?}, was {order:?}", sessions(window)));
            headless::press("j");
            true
        })),
        ("j in the held list", Box::new(move |app, window, elapsed| {
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            if window.get_sidebar_cursor() != order[1].as_str() || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(sessions(window) == order, "J steps to the next row as shown, and the list still holds");
            shot(&out8, "sidebar-06-frozen-under-keyboard");
            // The composer taking the keyboard counts as leaving the list.
            app.focus_composer();
            true
        })),
        ("caught up after the keyboard", Box::new(|app, window, elapsed| {
            let order = FROZEN_ORDER.with(|o| o.borrow().clone());
            if window.get_sidebar_focused() || sessions(window).first() != Some(&order[1]) || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(!app.list_frozen.get(), "the composer taking the keyboard lets the order go");
            check(sessions(window) == [order[1].clone(), order[0].clone()], &format!("and the list catches up in one update: {:?}", sessions(window)));
            // Triage: Rachel works, Mike waits for an answer.
            let set = control("/__control/agent", &serde_json::json!({"session": "rachel", "set": {"latest_state": "thinking", "busy": true}}))
                .and_then(|()| control("/__control/agent", &serde_json::json!({"session": "mike", "set": {"latest_state": "waiting", "busy": false, "last_message": "Which region?"}})));
            check(set.is_ok(), &format!("Rachel works and Mike waits for an answer: {set:?}"));
            true
        })),
        ("triage counts", Box::new(|_, window, elapsed| {
            if window.get_triage_working() < 1 || window.get_triage_needs() < 1 {
                check(elapsed < Duration::from_secs(5), &format!("the chips count who works ({}) and who needs you ({})", window.get_triage_working(), window.get_triage_needs()));
                return elapsed >= Duration::from_secs(5);
            }
            run_command(window, "list-working");
            true
        })),
        ("working", Box::new(move |_, window, elapsed| {
            let shown = sessions(window);
            if window.get_scope() != "working" || shown.contains(&"mike".to_owned()) || elapsed < Duration::from_millis(300) {
                check(elapsed < Duration::from_secs(5), &format!("Working lists the working chats only: {shown:?}"));
                return elapsed >= Duration::from_secs(5);
            }
            check(shown.contains(&"rachel".to_owned()), &format!("Rachel, at work, is in Working: {shown:?}"));
            shot(&out9, "sidebar-07-working");
            run_command(window, "list-needs-you");
            true
        })),
        ("needs you", Box::new(move |_, window, elapsed| {
            let shown = sessions(window);
            if window.get_scope() != "needs-you" || !shown.contains(&"mike".to_owned()) || elapsed < Duration::from_millis(300) {
                check(elapsed < Duration::from_secs(5), &format!("Needs you lists Mike, who waits for an answer: {shown:?}"));
                return elapsed >= Duration::from_secs(5);
            }
            check(!shown.contains(&"rachel".to_owned()), &format!("and not Rachel, who works: {shown:?}"));
            shot(&out10, "sidebar-08-needs-you");
            // S on Mike's row in the explorer snoozes him until his next message.
            run_command(window, "focus-sidebar");
            window.set_sidebar_cursor("mike".into());
            true
        })),
        ("snooze key", Box::new(|_, window, elapsed| {
            if !window.get_sidebar_focused() || elapsed < Duration::from_millis(200) {
                return false;
            }
            headless::press("s");
            true
        })),
        ("snoozed", Box::new(move |app, window, elapsed| {
            let shown = sessions(window);
            if shown.contains(&"mike".to_owned()) || window.get_triage_snoozed() != 1 {
                check(elapsed < Duration::from_secs(5), &format!("S snoozes Mike: out of Needs you ({shown:?}), one snoozed ({})", window.get_triage_snoozed()));
                return elapsed >= Duration::from_secs(5);
            }
            check(app.engine.borrow().settings().get(crate::triage::SETTING).and_then(|v| v.get("mike")).is_some(), "the snooze is kept on this device");
            run_command(window, "list-snoozed");
            true
        })),
        ("snoozed list", Box::new(move |_, window, elapsed| {
            let mike = window.get_chats().iter().find(|r| r.session == "mike");
            if window.get_scope() != "snoozed" || mike.is_none() || elapsed < Duration::from_millis(300) {
                check(elapsed < Duration::from_secs(5), "Snoozed lists Mike");
                return elapsed >= Duration::from_secs(5);
            }
            check(mike.is_some_and(|r| r.snoozed == "next message"), "his row says until when: his next message");
            shot(&out11, "sidebar-09-snoozed");
            run_command(window, "list-needs-you");
            // Mike writes again: the snooze ends.
            let set = control("/__control/agent", &serde_json::json!({"session": "mike", "set": {"last_message": "Never mind, I picked one."}}));
            check(set.is_ok(), "Mike writes a new message");
            true
        })),
        ("woken", Box::new(|_, window, elapsed| {
            let shown = sessions(window);
            if !shown.contains(&"mike".to_owned()) || window.get_triage_snoozed() != 0 {
                check(elapsed < Duration::from_secs(5), &format!("his next message wakes Mike: back in Needs you ({shown:?})"));
                return elapsed >= Duration::from_secs(5);
            }
            check(true, "a new message ends a snooze until the next message");
            run_command(window, "list-all");
            true
        })),
    ];
    run_stages(stages);
}
