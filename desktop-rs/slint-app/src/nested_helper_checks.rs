//! `--check nested-helper`: a running helper under a finished helper can be
//! found and opened from the chat list, and its finished parent shows as
//! active until it finishes (#937). One fixture: Rachel (root) and Mike her
//! helper, whose own result stays done and idle throughout; none archived.
//! Under the default view (scope All, no search) Nina, Mike's helper, starts
//! running; Rachel and then Mike are unfolded the ordinary way (L on the
//! row), Nina's drawn row is clicked and searched for, and she
//! finishes. Only Nina's row changes, through the Host's roster events;
//! Mike's fields are never touched after the fixture is set. Needs the fake
//! Host, so it proves the desktop's side only.

use std::time::Duration;

use serde_json::json;
use slint::Model;
use slint::platform::Key;

use super::{Stage, check, control, explorer_row, run_stages, shot};
use crate::headless;

/// The chat list as drawn: its accessible list items, top to bottom.
fn drawn_rows(window: &crate::AppWindow) -> Vec<String> {
    use i_slint_backend_testing::{AccessibleRole, ElementQuery};
    let mut rows: Vec<(f32, String)> = ElementQuery::from_root(window)
        .match_predicate(|e| e.accessible_role() == Some(AccessibleRole::ListItem))
        .find_all()
        .into_iter()
        .filter_map(|e| Some((e.absolute_position().y, e.accessible_label()?.to_string())))
        .collect();
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    rows.into_iter().map(|(_, label)| label).collect()
}

fn describe(app: &crate::App, window: &crate::AppWindow, when: &str) {
    let chats: Vec<String> = window
        .get_chats()
        .iter()
        .map(|c| format!("{}(depth {}, folded {}, sub-agents {}, helpers done {}, running helpers {})", c.session, c.depth, c.folded, c.fold_count, c.done_count, c.running_helpers))
        .collect();
    let engine = app.engine.borrow();
    let stored = |s: &str| engine.roster().find(s).map(|a| format!("{s}: helper_state {:?} busy {}", a.helper_state, a.busy)).unwrap_or_else(|| format!("{s}: absent"));
    println!("probe {when}: drawn rows {:?}; chats {:?}; selected {:?}; {}; {}", drawn_rows(window), chats,
        engine.selected_session(), stored("mike"), stored("nina"));
}

fn chat(window: &crate::AppWindow, session: &str) -> Option<crate::ChatRow> {
    window.get_chats().iter().find(|c| c.session == session)
}

fn mike_stored_done(app: &crate::App) -> bool {
    app.engine.borrow().roster().find("mike").is_some_and(|m| m.helper_state == "done" && !m.busy && m.parent_agent_id == "a1")
}

fn unfold(window: &crate::AppWindow, session: &str) {
    if let Some(app) = crate::app() {
        crate::commands::run(&app, window, "focus-sidebar");
    }
    window.set_sidebar_cursor(session.into());
    headless::press("l");
}

pub fn nested_helper_check(out: String) {
    let (o1, o2, o3, o4, o5) = (out.clone(), out.clone(), out.clone(), out.clone(), out);
    let stages: Vec<Stage> = vec![
        ("live", Box::new(|_, window, _| {
            if chat(window, "rachel").is_none() || chat(window, "mike").is_none() {
                return false;
            }
            let mid = control("/__control/agent", &json!({"session": "mike", "set": {
                "role": "helper", "parent_agent_id": "a1", "helper_state": "done", "busy": false, "latest_state": "idle"}}));
            check(mid.is_ok(), &format!("fixture: Rachel > Mike (helper, done, idle): {mid:?}"));
            true
        })),
        ("before the grandchild", Box::new(move |app, window, elapsed| {
            // A second for the list to settle on Mike's new fields.
            if !mike_stored_done(app) || elapsed < Duration::from_secs(1) {
                return false;
            }
            describe(app, window, "1 Mike done, no grandchild yet");
            let quiet = chat(window, "mike").is_none() && chat(window, "rachel").is_some_and(|r| r.running_helpers == 0);
            check(quiet, "with nothing below it, Mike shows as done: not listed, not counted running on Rachel's row");
            shot(&o1, "nested-01-parent-done");
            let added = control("/__control/add-agent", &json!({"session": "nina", "persona": "Nina"}));
            let leaf = control("/__control/agent", &json!({"session": "nina", "set": {
                "role": "helper", "parent_agent_id": "a2", "helper_state": "running", "busy": true,
                "latest_state": "working", "status_text": "Running the tests", "last_activity": 2500}}));
            check(added.is_ok() && leaf.is_ok(), &format!("Nina starts running under Mike: {added:?} {leaf:?}"));
            true
        })),
        ("grandchild running", Box::new(move |app, window, elapsed| {
            let running = app.engine.borrow().roster().find("nina").is_some_and(|n| n.parent_agent_id == "a2" && n.helper_state == "running" && n.busy);
            if !running {
                return false;
            }
            let active = chat(window, "rachel").is_some_and(|r| r.fold_count == 1 && r.running_helpers == 1);
            if !active && elapsed < Duration::from_secs(3) {
                return false;
            }
            describe(app, window, "2 Nina running");
            check(mike_stored_done(app), "Mike's own result stays done");
            check(active, "Mike shows as active: Rachel's row folds one sub-agent and counts one running helper");
            shot(&o2, "nested-02-parent-active");
            unfold(window, "rachel");
            true
        })),
        ("root unfolded", Box::new(|app, window, elapsed| {
            let open = chat(window, "rachel").is_some_and(|r| !r.folded);
            if !open && elapsed < Duration::from_secs(2) {
                return false;
            }
            describe(app, window, "3 L on Rachel");
            let listed = chat(window, "mike").is_some() && chat(window, "rachel").is_some_and(|r| r.done_count == 0);
            check(listed, "Mike is listed under Rachel among the active helpers, not under \"helpers done\"");
            if chat(window, "mike").is_some() {
                unfold(window, "mike");
            }
            true
        })),
        ("mid unfolded", Box::new(|app, window, elapsed| {
            let open = chat(window, "mike").is_some_and(|m| !m.folded) && chat(window, "nina").is_some();
            if !open && elapsed < Duration::from_secs(2) {
                return false;
            }
            describe(app, window, "4 L on Mike");
            check(chat(window, "mike").is_some_and(|m| m.running_helpers == 1), "Mike's row counts Nina running");
            match explorer_row("Nina") {
                Some((x, y, w, h)) => {
                    println!("probe Nina's drawn row at {x:.0},{y:.0} {w:.0}x{h:.0}; clicking it");
                    super::click_at(window, x + w / 2.0, y + h / 2.0);
                }
                None => println!("probe Nina has no drawn row to click"),
            }
            true
        })),
        ("opened", Box::new(move |app, window, elapsed| {
            let selected = app.engine.borrow().selected_session().to_owned();
            if selected != "nina" && elapsed < Duration::from_secs(3) {
                return false;
            }
            describe(app, window, "5 after the click");
            check(selected == "nina", &format!("clicking the running grandchild's row opens its chat (selected {selected:?})"));
            shot(&o3, "nested-03-opened");
            window.invoke_focus_search();
            true
        })),
        ("search", Box::new(|_, window, _| {
            if !window.get_search_focused() {
                return false;
            }
            headless::type_text("nin");
            true
        })),
        ("searched", Box::new(|app, window, elapsed| {
            let only_nina = window.get_chats().iter().map(|c| c.session.to_string()).collect::<Vec<_>>() == ["nina"];
            if !only_nina && elapsed < Duration::from_secs(3) {
                return false;
            }
            describe(app, window, "6 search \"nin\" (flat)");
            check(only_nina, "a search finds the running grandchild");
            for _ in 0..3 {
                headless::press(Key::Backspace);
            }
            true
        })),
        ("search cleared", Box::new(|_, window, elapsed| {
            if chat(window, "rachel").is_none() && elapsed < Duration::from_secs(3) {
                return false;
            }
            let done = control("/__control/agent", &json!({"session": "nina", "set": {
                "helper_state": "done", "busy": false, "latest_state": "idle", "status_text": ""}}));
            check(done.is_ok(), &format!("Nina, the last active helper below Mike, finishes: {done:?}"));
            true
        })),
        ("grandchild done", Box::new(move |app, window, elapsed| {
            let finished = app.engine.borrow().roster().find("nina").is_some_and(|n| n.helper_state == "done" && !n.busy);
            if !finished {
                return false;
            }
            let folded = chat(window, "mike").is_none() && chat(window, "rachel").is_some_and(|r| r.done_count == 1 && r.running_helpers == 0);
            if !folded && elapsed < Duration::from_secs(3) {
                return false;
            }
            describe(app, window, "7 Nina done");
            check(mike_stored_done(app), "Mike's own result is still done, never changed by the check");
            check(folded, "Mike shows as done again by itself: back under Rachel's \"1 helper done\", no running helpers");
            shot(&o4, "nested-04-parent-done-again");
            window.invoke_done_helpers_toggled("a1".into());
            true
        })),
        ("done line opened", Box::new(move |app, window, elapsed| {
            let listed = chat(window, "mike").is_some();
            if !listed && elapsed < Duration::from_secs(3) {
                return false;
            }
            describe(app, window, "8 \"1 helper done\" opened");
            check(listed, "the \"helpers done\" line still opens the finished branch");
            shot(&o5, "nested-05-done-line-open");
            true
        })),
    ];
    run_stages(stages);
}

/// A write to the real Host the app is connected to, with its token.
fn host_post(path: &str, body: &serde_json::Value) -> Result<String, String> {
    use std::io::{Read, Write};
    let base = std::env::var("CLARP_BASE_URL").map_err(|e| e.to_string())?;
    let url = super::url_host(&base).ok_or_else(|| format!("not a loopback Host: {base}"))?;
    let token = std::env::var("CLARP_TOKEN").unwrap_or_default();
    let body = body.to_string();
    let mut stream = std::net::TcpStream::connect(&url).map_err(|e| e.to_string())?;
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {url}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).map_err(|e| e.to_string())?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).map_err(|e| e.to_string())?;
    let status = reply.lines().next().unwrap_or_default().to_owned();
    let answer = reply.split("\r\n\r\n").nth(1).unwrap_or_default().to_owned();
    if status.starts_with("HTTP/1.1 200") { Ok(answer) } else { Err(format!("{status} {answer}")) }
}

/// What the app holds for `session`: (helper_state, busy).
fn held(app: &crate::App, session: &str) -> Option<(String, bool)> {
    app.engine.borrow().roster().find(session).map(|a| (a.helper_state.clone(), a.busy))
}

/// `--check nested-helper-host`: the same story against a real, disposable
/// Host (on the scripted backend): root-937 > middle-937 > leaf-937, made
/// through POST /agents. The middle helper's own result is set to done once
/// (POST /agent-helper-state) before the leaf works and never again; the
/// leaf runs one real turn ("sleep 6") that ends by itself. Run it with
/// CLARP_BASE_URL and CLARP_TOKEN naming that Host, never a live one.
pub fn nested_helper_host_check(out: String) {
    let (o1, o2, o3) = (out.clone(), out.clone(), out);
    let name = |app: &crate::App, session: &str| app.engine.borrow().roster().find(session).map(|a| clarp_core::protocol::display_name(a).to_owned()).unwrap_or_default();
    let stages: Vec<Stage> = vec![
        ("made", Box::new(|_, _, elapsed| {
            if elapsed < Duration::from_secs(2) {
                return false;
            }
            let made = host_post("/agents", &json!({"name": "Rootie", "backend": "scripted", "session": "root-937"}))
                .and_then(|_| host_post("/agents", &json!({"name": "Middle", "backend": "scripted", "role": "helper", "parent": "root-937", "session": "middle-937"})))
                .and_then(|_| host_post("/agents", &json!({"name": "Leafy", "backend": "scripted", "role": "helper", "parent": "middle-937", "session": "leaf-937"})))
                .and_then(|_| host_post("/agent-helper-state", &json!({"session": "middle-937", "state": "done"})));
            check(made.is_ok(), &format!("disposable Host: root-937 > middle-937 (result set done once) > leaf-937 (running, no turn): {made:?}"));
            true
        })),
        ("listed", Box::new(move |app, window, elapsed| {
            let ready = held(app, "leaf-937").is_some() && held(app, "middle-937").is_some() && chat(window, "root-937").is_some();
            if !ready || elapsed < Duration::from_secs(1) {
                return false;
            }
            describe_sessions(app, window, "1 made", &["middle-937", "leaf-937"]);
            let sent = host_post("/send", &json!({"session": "leaf-937", "text": "sleep 6", "client_msg_id": "leaf-work-937"}));
            check(sent.is_ok(), &format!("the leaf starts a real turn: {sent:?}"));
            true
        })),
        ("leaf working", Box::new(move |app, window, _| {
            if !held(app, "leaf-937").is_some_and(|(_, busy)| busy) {
                return false;
            }
            describe_sessions(app, window, "2 leaf at work", &["middle-937", "leaf-937"]);
            let active = chat(window, "root-937").is_some_and(|r| r.fold_count == 1 && r.running_helpers >= 1);
            check(active, "the middle helper shows as active: the root folds one sub-agent and counts it running");
            shot(&o1, "host-01-middle-active");
            unfold(window, "root-937");
            true
        })),
        ("root open", Box::new(move |app, window, elapsed| {
            let open = chat(window, "middle-937").is_some_and(|m| m.done_count == 0) && chat(window, "root-937").is_some_and(|r| !r.folded);
            if !open && elapsed < Duration::from_secs(2) {
                return false;
            }
            describe_sessions(app, window, "3 L on the root", &["middle-937", "leaf-937"]);
            check(open, "the middle helper is listed among the root's active helpers");
            unfold(window, "middle-937");
            true
        })),
        ("middle open", Box::new(move |app, window, elapsed| {
            let leaf = name(app, "leaf-937");
            let row = explorer_row(&leaf);
            if row.is_none() && elapsed < Duration::from_secs(2) {
                return false;
            }
            describe_sessions(app, window, "4 L on the middle", &["middle-937", "leaf-937"]);
            match row {
                Some((x, y, w, h)) => {
                    println!("probe {leaf}'s drawn row at {x:.0},{y:.0} {w:.0}x{h:.0}; clicking it");
                    super::click_at(window, x + w / 2.0, y + h / 2.0);
                }
                None => println!("probe {leaf} has no drawn row to click"),
            }
            true
        })),
        ("leaf open", Box::new(move |app, window, elapsed| {
            let selected = app.engine.borrow().selected_session().to_owned();
            if selected != "leaf-937" && elapsed < Duration::from_secs(3) {
                return false;
            }
            describe_sessions(app, window, "5 after the click", &["middle-937", "leaf-937"]);
            check(selected == "leaf-937", &format!("clicking the running leaf's row opens its chat (selected {selected:?})"));
            check(held(app, "leaf-937").is_some_and(|(_, busy)| busy), "the leaf was still at work when opened");
            shot(&o2, "host-02-leaf-open");
            true
        })),
        ("leaf ended", Box::new(move |app, window, elapsed| {
            let ended = held(app, "leaf-937").is_some_and(|(state, busy)| !busy && state != "running");
            let folded = chat(window, "middle-937").is_none() && chat(window, "root-937").is_some_and(|r| r.done_count == 1 && r.running_helpers == 0);
            if !(ended && folded) && elapsed < Duration::from_secs(14) {
                return false;
            }
            describe_sessions(app, window, "6 the leaf's turn ended by itself", &["middle-937", "leaf-937"]);
            check(ended, "the leaf's turn ended and the Host stopped calling it running");
            check(held(app, "middle-937").is_some_and(|(state, busy)| state == "done" && !busy), "the middle helper reads its own result, done");
            check(folded, "the middle helper shows as done by itself: under the root's \"1 helper done\", nothing counted running");
            shot(&o3, "host-03-middle-done");
            true
        })),
    ];
    run_stages(stages);
}

fn describe_sessions(app: &crate::App, window: &crate::AppWindow, when: &str, sessions: &[&str]) {
    let chats: Vec<String> = window
        .get_chats()
        .iter()
        .map(|c| format!("{}(depth {}, folded {}, sub-agents {}, helpers done {}, running helpers {})", c.session, c.depth, c.folded, c.fold_count, c.done_count, c.running_helpers))
        .collect();
    let held: Vec<String> = sessions.iter().map(|s| format!("{s}: {:?}", held(app, s))).collect();
    println!("probe {when}: drawn rows {:?}; chats {:?}; selected {:?}; held (helper_state, busy) {:?}", drawn_rows(window), chats,
        app.engine.borrow().selected_session(), held);
}
