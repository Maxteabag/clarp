use super::*;

pub(super) fn transcript_check(out: String) {
    {
    let tools = serde_json::json!({"session": "rachel", "turns": [
        {"id": "t1", "role": "user", "text": "Run the build"},
        {"id": "t2", "role": "assistant", "text": "", "activity_count": 2, "tool_details_available": true},
        {"id": "t3", "role": "assistant", "text": "", "activity_count": 1, "tool_details_available": true},
        {"id": "t4", "role": "assistant", "text": "I read **main.rs**.",
         "tools": [{"name": "Read", "file_path": "src/main.rs", "status": "completed", "result": "fn main() {}"},
                   {"name": "Bash", "command": "sleep 60", "status": "failed", "result": "<tool_use_error>Blocked: standalone sleep 60.</tool_use_error>"}]},
        {"id": "t5", "role": "assistant", "text": "Done."},
        // A reply with a spoken gist, and one that is only spoken (#823).
        {"id": "t6", "role": "assistant", "text": "<speak>Sure, the gist: <vox>um,</vox> the build is green.</speak>\n## Build report\n\nAll **42** tests pass."},
        {"id": "t7", "role": "assistant", "text": "<speak>Anything else?</speak>"},
    ]});
    let fill = |count: usize| serde_json::json!({"session": "mike", "count": count, "prefix": "Line"});
    let out_spoken = out.clone();
    let out2 = out.clone();
    let out3 = out.clone();
    let out_wide = out.clone();
    let out_wide_start = out.clone();
    let offset = Rc::new(Cell::new(0.0f32));
    let offset2 = offset.clone();
    let stages: Vec<Stage> = vec![
        ("live", Box::new(move |app, _, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(control("/__control/turns", &tools).is_ok(), "the Host takes a transcript with tool calls");
            app.engine.borrow_mut().select("rachel");
            crate::pump();
            true
        })),
        ("spoken summary", Box::new(move |_, window, elapsed| {
            let rows = rows(window);
            let (Some(gist), Some(only)) = (rows.iter().find(|r| r.id == "t6"), rows.iter().find(|r| r.id == "t7")) else { return false };
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            let first = gist.blocks.row_data(0);
            check(gist.spoken == "Sure, the gist: the build is green.", &format!("a reply's spoken part is its summary line, fillers out: {:?}", gist.spoken));
            check(
                first.as_ref().is_some_and(|b| b.kind == "heading") && gist.blocks.iter().all(|b| !format!("{:?}", b.styled).contains("gist")),
                "the written part is the reply's Markdown, opening with its heading, without the gist",
            );
            check(spoken_drawn("spoken:t6"), "the summary line is drawn");
            let words: Vec<String> = only.blocks.iter().map(|b| format!("{:?}", b.styled)).collect();
            check(
                only.spoken.is_empty() && only.blocks.row_count() == 1 && words[0].contains("Anything else?"),
                &format!("a reply that is only spoken shows its words once, as its text: {:?} / {words:?}", only.spoken),
            );
            check(!spoken_drawn("spoken:t7"), "a spoken-only reply draws no summary line");
            shot(&out_spoken, "transcript-00-spoken-summary");
            true
        })),
        ("tool rows fold", Box::new(|_, window, _| {
            let rows = rows(window);
            let Some(group) = rows.iter().find(|r| !r.group_id.is_empty()) else { return false };
            check(group.activity_label.starts_with("3 tool calls"), &format!("old activity folds into one row: {:?}", group.activity_label));
            check(!group.expanded && group.tools.row_count() == 0, "a folded group shows no tool cards");
            let read = rows.iter().find(|r| r.id == "t4");
            check(read.is_some_and(|r| r.activity_label == "2 tool calls" && !r.expanded), "a reply's own tool calls are folded behind its toggle");
            window.invoke_toggle_activity(app_now().active_id(), group.id.clone(), group.group_id.clone());
            window.invoke_toggle_activity(app_now().active_id(), "t4".into(), "".into());
            true
        })),
        ("tools open with details", Box::new(move |_, window, _| {
            let rows = rows(window);
            let Some(group) = rows.iter().find(|r| !r.group_id.is_empty()) else { return false };
            if !group.expanded || group.tools.row_count() < 2 {
                return false;
            }
            let names: Vec<String> = group.tools.iter().map(|t| t.name.to_string()).collect();
            check(names.iter().all(|n| n == "Bash"), &format!("opening a group fetches the tool calls the Host left out: {names:?}"));
            let read = rows.iter().find(|r| r.id == "t4").expect("t4");
            let tool = read.tools.row_data(0);
            check(
                read.expanded && tool.as_ref().is_some_and(|t| t.name == "Read" && t.summary == "src/main.rs" && t.detail.contains("fn main")),
                "a reply's tool card shows name, file and result",
            );
            // A refused tool says why in plain words, without the runtime's tags.
            let refused = read.tools.row_data(1).map(|t| t.detail.to_string()).unwrap_or_default();
            check(refused.contains("Blocked: standalone sleep 60.") && !refused.contains("tool_use_error"), &format!("a refused tool's reason shows without its tags: {refused:?}"));
            shot(&out2, "transcript-01-tools");
            true
        })),
        ("folds again", Box::new(move |app, window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            let rows_now = rows(window);
            let group = rows_now.iter().find(|r| !r.group_id.is_empty()).expect("group");
            window.invoke_toggle_activity(app_now().active_id(), group.id.clone(), group.group_id.clone());
            let folded = rows(window).iter().find(|r| !r.group_id.is_empty()).is_some_and(|r| !r.expanded);
            check(folded, "a second toggle folds the group");
            check(control("/__control/fill", &fill(80)).is_ok(), "the Host takes a long chat");
            app.engine.borrow_mut().select("mike");
            crate::pump();
            true
        })),
        ("long chat follows", Box::new(|_, window, elapsed| {
            if rows(window).len() < 80 || elapsed < Duration::from_millis(600) {
                return false;
            }
            check(report().follows && report().at_end, &format!("a chat opens at its latest message (follows {}, at end {}, offset {})", report().follows, report().at_end, report().offset));
            app_now().focus_transcript();
            true
        })),
        ("transcript keyboard", Box::new(|_, _window, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::PageUp);
            headless::press(slint::platform::Key::PageUp);
            true
        })),
        ("paused", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            check(report().transcript_focused, "Escape-style focus gives the transcript the keyboard");
            check(!report().follows && !report().at_end, "Page Up scrolls back and stops following");
            offset.set(report().offset);
            check(control("/__control/fill", &fill(90)).is_ok(), "the Host adds rows");
            true
        })),
        ("stays put", Box::new(move |_, window, elapsed| {
            if rows(window).len() < 90 || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(!report().follows, "new rows do not pull a reader who scrolled up");
            let moved = (report().offset - offset2.get()).abs();
            check(moved < 1.0, &format!("the reader's place holds ({moved}px)"));
            // Up to the top, then back down by paging alone (no End).
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("at the top", Box::new(|_, _window, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            for _ in 0..80 {
                headless::press(slint::platform::Key::PageDown);
            }
            true
        })),
        ("paged down", Box::new(|_, _window, elapsed| {
            if elapsed < Duration::from_millis(600) {
                return false;
            }
            check(report().at_end, &format!("paging down from the top reaches the latest again (offset {}, at end {})", report().offset, report().at_end));
            headless::press(slint::platform::Key::End);
            true
        })),
        ("resumes", Box::new(move |_, _window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            check(report().follows && report().at_end, "End returns to the latest and follows again");
            check(control("/__control/fill", &fill(100)).is_ok(), "the Host adds more rows");
            true
        })),
        ("follows new rows", Box::new(move |_, window, elapsed| {
            if rows(window).len() < 100 || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(report().at_end, "following keeps the latest in view as rows arrive");
            shot(&out3, "transcript-02-following");
            let long = serde_json::json!({"session": "long", "count": 250, "prefix": "Line"});
            check(
                control("/__control/add-agent", &serde_json::json!({"session": "long"})).is_ok() && control("/__control/fill", &long).is_ok(),
                "the Host holds a chat longer than one page",
            );
            true
        })),
        ("open the long chat", Box::new(|app, _, _| {
            if app.engine.borrow().roster().find("long").is_none() {
                return false;
            }
            app.engine.borrow_mut().select("long");
            crate::pump();
            true
        })),
        ("one page", Box::new(|_, window, elapsed| {
            let rows = rows(window);
            if rows.len() != 100 || rows.last().is_none_or(|r| r.id != "long-249") || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(rows[0].id == "long-150", &format!("the chat loads its latest page: first {}", rows[0].id));
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("older page", Box::new(|_, window, elapsed| {
            let rows = rows(window);
            if rows.len() < 200 || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(rows[0].id == "long-50" && rows.len() == 200, &format!("reaching the top loads the page before: first {}", rows[0].id));
            check(
                !report().follows && report().offset < -1000.0,
                &format!("the reader stays on the row they were reading ({}px)", report().offset),
            );
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("oldest page", Box::new(|app, window, elapsed| {
            let rows = rows(window);
            if rows.len() < 250 || elapsed < Duration::from_millis(500) {
                return false;
            }
            check(rows[0].id == "long-0", "the next page reaches the first message");
            check(app.engine.borrow().conversation("long").is_some_and(|c| !c.has_more()), "and there is nothing older to load");
            // A settled turn whose first row holds text and a tool call, as
            // a Host with turn summaries sends it.
            let at = |s: u32| format!("2026-11-25T10:00:{s:02}Z");
            let turn = serde_json::json!({"session": "rachel", "turns": [
                {"id": "o-u1", "role": "user", "text": "Run it", "origin": "user", "trace_id": "o-t1", "timestamp": at(0)},
                {"id": "o-a1", "role": "assistant", "text": "PRELUDE: running it now.", "phase": "final", "trace_id": "o-t1", "timestamp": at(1),
                 "tools": [{"name": "Bash", "summary": "sleep 60", "status": "failed", "id": "o-c1", "command": "sleep 60", "result": "<tool_use_error>Blocked.</tool_use_error>"}]},
                {"id": "o-a2", "role": "assistant", "text": "FINALE: it was blocked.", "phase": "final", "trace_id": "o-t1", "timestamp": at(6),
                 "turn": {"turn_id": "o-t1", "status": "completed", "started_at_ms": 1_000, "ended_at_ms": 7_000, "worked_ms": 6_000, "tool_count": 1}},
                {"id": "o-u2", "role": "user", "text": "Say hi", "origin": "user", "trace_id": "o-t2", "timestamp": at(30)},
                {"id": "o-a3", "role": "assistant", "text": "Hi!", "phase": "final", "trace_id": "o-t2", "timestamp": at(31)},
            ]});
            check(control("/__control/turns", &turn).is_ok(), "the Host takes a settled turn with text and a tool in one row");
            check(control("/__control/turn-summary", &serde_json::json!({"on": true})).is_ok(), "the Host sends turn summaries");
            app.engine.borrow_mut().select("rachel");
            app.engine.borrow_mut().reconnect();
            true
        })),
        ("text before its tool", Box::new(|app, window, elapsed| {
            let ids: Vec<String> = rows(window).iter().map(|r| r.id.to_string()).collect();
            let at = |id: &str| ids.iter().position(|i| i == id);
            let tool = ids.iter().position(|i| i.contains("o-c1"));
            let ready = app.engine.borrow().log_turn_summary() && at("o-a3").is_some() && tool.is_some();
            if !ready {
                check(elapsed < Duration::from_secs(8), &format!("the settled turn is drawn with its tool row: {ids:?}"));
                return elapsed >= Duration::from_secs(8);
            }
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            // Its text came with its own tool and words followed: said along
            // the way, as live drew it (#827). Grouped folds it with the work;
            // the refused tool stays in view, then the answer.
            let fold = at("live:fold:o-t1");
            check(at("o-a1").is_none() && fold.is_some_and(|f| Some(f) < tool) && tool < at("o-a2"),
                &format!("settled, the text folds with the work as live folded it, the refused tool and then the answer stay: {ids:?}"));
            // A table wider than the chat (eight columns).
            let header = "| Agent | Host | Region | Backend | Model | Context used | Queue | Last note |";
            let rule = "|---|---|---|---|---|---|---|---|";
            let line = |i: usize| format!("| agent-{i} | build-host-{i}.example | europe-north1-a | claude-code | opus-five-five | 412K of 1M tokens | {i} waiting | finished the migration and wrote the report |");
            let table = format!("Here is the fleet:\n\n{header}\n{rule}\n{}\n{}\n{}", line(1), line(2), line(3));
            let wide = serde_json::json!({"session": "rachel", "turns": [
                {"id": "w-u", "role": "user", "text": "Show the fleet"},
                {"id": "w-a", "role": "assistant", "text": table},
            ]});
            check(control("/__control/turns", &wide).is_ok(), "the Host takes a reply with an eight-column table");
            true
        })),
        ("wide table", Box::new(move |_, window, elapsed| {
            use i_slint_backend_testing::ElementQuery;
            let shown = rows(window).iter().any(|r| r.id == "w-a");
            let find = |id: &str| {
                let id = id.to_owned();
                ElementQuery::from_root(window).match_predicate(move |e| e.accessible_id().is_some_and(|a| a == id.as_str()) && e.size().width > 0.0).find_first()
            };
            let scroll = find("table-scroll");
            if !shown || scroll.is_none() || elapsed < Duration::from_millis(500) {
                check(elapsed < Duration::from_secs(8), &format!("a table wider than the chat says it scrolls sideways (row shown {shown})"));
                return elapsed >= Duration::from_secs(8);
            }
            let chat = find(&format!("chat:{}", app_now().active_id()));
            if let (Some(chat), Some(scroll)) = (chat, scroll.as_ref()) {
                let (c, t) = (rect(&chat), rect(scroll));
                check(t.0 >= c.0 - 0.5 && t.0 + t.2 <= c.0 + c.2 + 0.5, &format!("the table stays inside the chat, its rest a scroll away: table {t:?}, chat {c:?}"));
            }
            check(scroll.as_ref().and_then(|e| e.accessible_label()).is_some_and(|l| l.starts_with("8 columns")), "it names its eight columns");
            shot(&out_wide_start, "transcript-wide-table-start");
            if let Some(e) = scroll {
                e.invoke_accessible_default_action();
            }
            true
        })),
        ("wide table end", Box::new(move |_, _, elapsed| {
            if elapsed < Duration::from_millis(400) {
                return false;
            }
            shot(&out_wide, "transcript-wide-table-end");
            true
        })),
    ];
    let _ = out;
    run_stages(stages);
    }
}
