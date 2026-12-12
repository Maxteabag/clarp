use super::*;

// ---- plan

pub(super) fn plan_stages(out: &str) -> Vec<Stage> {
    let (out, out2) = (out.to_owned(), out.to_owned());
    let ids = ["plan-ship", "plan-done", "plan-blocked", "plan-missing", "plan-last"];
    let before: Rc<RefCell<Vec<(String, f32)>>> = Rc::default();
    let before2 = before.clone();
    let mut stages = load_chat("art-plan", &["plan"]);
    stages.extend::<Vec<Stage>>(vec![
        ("plan cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            let ship = card(window, "plan-ship").expect("ship");
            // iOS counts items and subtasks completed against the plan's total.
            check(ship.label == "PLAN" && ship.progress_count == "2/5" && (ship.progress_value - 0.4).abs() < 0.01, &format!("a plan's progress: {:?} {}", ship.progress_count, ship.progress_value));
            check(ship.current == "Port the transcript to Slint without changing how it scrolls for a reader who is up", &format!("and the step under way: {:?}", ship.current));
            check(ship.action == "Open plan", &format!("it opens: {:?}", ship.action));
            let done = card(window, "plan-done").expect("done");
            check(done.progress_count == "1/1" && done.progress_value >= 0.99 && done.current.is_empty(), &format!("a finished plan: {:?} {:?}", done.progress_count, done.current));
            let blocked = card(window, "plan-blocked").expect("blocked");
            check(blocked.badge == "Failed" && blocked.failed, &format!("a blocked plan shows as failed: {:?}", blocked.badge));
            check(blocked.current == "Wait for the DBA" && blocked.current_blocked, &format!("and names its blocked step: {:?}", blocked.current));
            let missing = card(window, "plan-missing").expect("missing");
            check(missing.progress_value < 0.0 && missing.current == "Plan details unavailable" && missing.action.is_empty(), &format!("a plan without its details says so: {:?}", missing.current));
            app.focus_transcript();
            true
        })),
        ("plan keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("plan first card", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if shown.first().map(String::as_str) != Some("plan-ship") && elapsed < Duration::from_secs(3) {
                if elapsed.as_millis() % 500 < 100 {
                    headless::press(slint::platform::Key::Home);
                }
                return false;
            }
            shot(&out, "artifacts-05-plan");
            headless::press("j");
            headless::press("o");
            true
        })),
        ("plan opens", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "report" {
                return elapsed > Duration::from_secs(2) && { check(false, &format!("O opens the plan: overlay {:?}", window.get_overlay())); true };
            }
            check(window.global::<crate::ReportBridge>().get_title() == "Ship the Slint desktop client to the beta group before the end of the quarter", "the plan opens in the report viewer, under its title");
            check(window.global::<crate::ReportBridge>().get_summary() == "Ship 2.0 · Beta testers on the Slint app · 2/5 done", &format!("with its plan, goal and progress: {:?}", window.global::<crate::ReportBridge>().get_summary()));
            // Three items and two subtasks, a row each under the header.
            let rows = window.global::<crate::ReportBridge>().get_blocks().iter().find(|b| b.kind == "table").map(|b| b.rows.row_count()).unwrap_or(0);
            check(rows == 6, &format!("and every item and subtask, a row each: {rows} rows"));
            shot(&out2, "artifacts-05b-plan-open");
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("plan closed", Box::new(|_, window, elapsed| {
            // The viewer had the keyboard: the chat gets it back a moment later.
            if (!window.get_overlay().is_empty() || !report().transcript_focused) && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(window.get_overlay().is_empty() && report().transcript_focused, "Escape closes it, back on the chat");
            headless::press(slint::platform::Key::End);
            true
        })),
        ("plans move on", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if !shown.contains(&"plan-last".to_owned()) && elapsed < Duration::from_secs(3) {
                return false;
            }
            *before.borrow_mut() = crate::artifacts_view::card_heights(app);
            let more = "";
            check(control("/__control/artifact-settle", &json!({"session": "art-plan", "more": more})).is_ok(), "the Host moves the plans on");
            true
        })),
        ("plans moved on", Box::new(move |app, window, elapsed| {
            let moved = card(window, "plan-ship").is_some_and(|c| c.current == "Write the release notes" && c.progress_count == "4/5")
                && card(window, "plan-last").is_some_and(|c| c.progress_count == "2/2" && c.current.is_empty());
            if !moved || elapsed < Duration::from_millis(800) {
                return elapsed > Duration::from_secs(5) && { check(false, "the plans move on: the next step under way, the last plan done"); true };
            }
            let changed = changed_heights(&before2.borrow(), &crate::artifacts_view::card_heights(app));
            let measured: Vec<String> = before2.borrow().iter().map(|(id, _)| id.clone()).collect();
            check(measured.contains(&"plan-last".to_owned()) && changed.is_empty(), &format!("a plan moving on or finishing keeps its height: {changed:?} of {measured:?}"));
            true
        })),
    ]);
    stages
}

// ---- document

pub(super) fn document_stages(out: &str) -> Vec<Stage> {
    let (out, out2) = (out.to_owned(), out.to_owned());
    let ids = ["doc-spec", "doc-summary", "doc-huge"];
    let mut stages = load_chat("art-document", &["document"]);
    stages.extend::<Vec<Stage>>(vec![
        ("document cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            let spec = card(window, "doc-spec").expect("spec");
            check(spec.label == "DOCUMENT" && spec.action == "Open document", &format!("a document offers to open: {:?} {:?}", spec.label, spec.action));
            check(
                spec.preview.starts_with("Slint client: design notes · The transcript keeps its offset") && !spec.preview.contains('#') && !spec.preview.contains("**") && !spec.preview.contains("fn main"),
                &format!("its first lines as plain text: {:?}", spec.preview),
            );
            let summary = card(window, "doc-summary").expect("summary");
            check(summary.badge == "Draft" && summary.preview.is_empty() && summary.summary.starts_with("Only a summary") && summary.action.is_empty(), &format!("without a body, its summary and nothing to open: {:?} {:?}", summary.preview, summary.action));
            app.focus_transcript();
            true
        })),
        ("document keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::End);
            true
        })),
        ("huge document", Box::new(move |app, _, elapsed| {
            if !crate::artifacts_view::on_screen(app).contains(&"doc-huge".to_owned()) && elapsed < Duration::from_secs(3) {
                return false;
            }
            shot(&out, "artifacts-06-document");
            headless::press("k");
            headless::press("o");
            true
        })),
        ("document opens", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "report" {
                return elapsed > Duration::from_secs(2) && { check(false, &format!("O opens the document: overlay {:?}", window.get_overlay())); true };
            }
            let blocks = window.global::<crate::ReportBridge>().get_blocks().row_count();
            check(window.global::<crate::ReportBridge>().get_title() == "A very long report" && blocks >= 200, &format!("the whole document in the report viewer: {:?}, {blocks} blocks", window.global::<crate::ReportBridge>().get_title()));
            shot(&out2, "artifacts-06b-document-open");
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("document closed", Box::new(|_, window, elapsed| {
            if !window.get_overlay().is_empty() && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(window.get_overlay().is_empty(), "Escape closes it");
            true
        })),
    ]);
    stages
}

// ---- research

pub(super) fn research_stages(out: &str) -> Vec<Stage> {
    let (out, out2) = (out.to_owned(), out.to_owned());
    let ids = ["res-market", "res-html", "res-plain"];
    let mut stages = load_chat("art-research", &["research"]);
    stages.extend::<Vec<Stage>>(vec![
        ("research cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            let market = card(window, "res-market").expect("market");
            check(market.label == "RESEARCH" && market.action == "Open research" && market.preview.starts_with("Findings · Most clients ship Electron"), &format!("research shows its first lines and opens: {:?} {:?}", market.action, market.preview));
            // iOS lists only https sources; the count says how many open.
            check(market.sources == "2 sources", &format!("and how many sources it cites: {:?}", market.sources));
            let html = card(window, "res-html").expect("html");
            check(html.preview.starts_with("Market · Growth is 12% a year") && !html.preview.contains("steal"), &format!("an HTML body reads as its text, scripts dropped: {:?}", html.preview));
            check(card(window, "res-plain").is_some_and(|c| c.sources.is_empty()), "no sources, no sources line");
            let detail = crate::artifacts_view::detail(app, "res-market").map(|d| clarp_core::json::string(&d, "body")).unwrap_or_default();
            check(
                detail.contains("Most clients ship") && detail.contains("[Gartner forecast](https://gartner.example/r)") && detail.contains("[Vendor blog](https://vendor.example/b)") && !detail.contains("insecure.example"),
                &format!("opened, its body and its https sources as links: {detail:?}"),
            );
            app.focus_transcript();
            true
        })),
        ("research keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("research first card", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if shown.first().map(String::as_str) != Some("res-market") && elapsed < Duration::from_secs(3) {
                if elapsed.as_millis() % 500 < 100 {
                    headless::press(slint::platform::Key::Home);
                }
                return false;
            }
            shot(&out, "artifacts-07-research");
            headless::press("j");
            headless::press("o");
            true
        })),
        ("research opens", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "report" {
                return elapsed > Duration::from_secs(2) && { check(false, &format!("O opens the research: overlay {:?}", window.get_overlay())); true };
            }
            check(window.global::<crate::ReportBridge>().get_title().starts_with("Desktop agent clients in 2026") && window.global::<crate::ReportBridge>().get_kind() == "RESEARCH", &format!("in the report viewer, as research: {:?}", window.global::<crate::ReportBridge>().get_kind()));
            shot(&out2, "artifacts-07b-research-open");
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("research closed", Box::new(|_, window, elapsed| {
            if !window.get_overlay().is_empty() && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(window.get_overlay().is_empty(), "Escape closes it");
            true
        })),
    ]);
    stages
}

// ---- code_change

pub(super) fn code_change_stages(out: &str) -> Vec<Stage> {
    let (out, out2) = (out.to_owned(), out.to_owned());
    let ids = ["cc-big", "cc-bare", "cc-failed"];
    let mut stages = load_chat("art-code", &["code_change"]);
    stages.extend::<Vec<Stage>>(vec![
        ("code cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            let big = card(window, "cc-big").expect("big");
            check(big.label == "CODE CHANGE" && big.repo == "clarp · slint-artifacts" && big.action == "Open change", &format!("a change says where: {:?} {:?}", big.repo, big.action));
            check(big.files == "12 files" && big.additions == "+840" && big.deletions == "−132", &format!("and how much: {:?} {:?} {:?}", big.files, big.additions, big.deletions));
            let bare = card(window, "cc-bare").expect("bare");
            check(bare.repo == "Repository" && bare.files.is_empty() && bare.additions.is_empty() && bare.action.is_empty(), &format!("one without details names no repository and opens nothing: {:?} {:?}", bare.repo, bare.action));
            let failed = card(window, "cc-failed").expect("failed");
            check(failed.badge == "Failed" && failed.files == "1 file" && failed.additions == "+0" && failed.deletions == "−3", &format!("a failed one keeps its numbers: {:?} {:?}", failed.badge, failed.files));
            app.focus_transcript();
            true
        })),
        ("code keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("code first card", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if shown.first().map(String::as_str) != Some("cc-big") && elapsed < Duration::from_secs(3) {
                if elapsed.as_millis() % 500 < 100 {
                    headless::press(slint::platform::Key::Home);
                }
                return false;
            }
            shot(&out, "artifacts-08-code-change");
            headless::press("j");
            headless::press("o");
            true
        })),
        ("code opens", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "report" {
                return elapsed > Duration::from_secs(2) && { check(false, &format!("O opens the change: overlay {:?}", window.get_overlay())); true };
            }
            let blocks: Vec<crate::MessageBlock> = window.global::<crate::ReportBridge>().get_blocks().iter().collect();
            let diff = blocks.iter().find(|b| b.kind == "code").map(|b| b.text.to_string()).unwrap_or_default();
            check(window.global::<crate::ReportBridge>().get_kind() == "CODE CHANGE" && window.global::<crate::ReportBridge>().get_summary() == "clarp · slint-artifacts · 4560a8ed", &format!("the change, where and which commit: {:?} {:?}", window.global::<crate::ReportBridge>().get_kind(), window.global::<crate::ReportBridge>().get_summary()));
            check(diff.contains("-fn main() {}") && diff.contains("+    println!(\"cards\");"), &format!("with its diff: {diff:?}"));
            check(blocks.len() >= 2, "and a link to its source");
            shot(&out2, "artifacts-08b-code-change-open");
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("code closed", Box::new(|_, window, elapsed| {
            if !window.get_overlay().is_empty() && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(window.get_overlay().is_empty(), "Escape closes it");
            true
        })),
    ]);
    stages
}

// ---- data

pub(super) fn data_stages(out: &str) -> Vec<Stage> {
    let (out, out2) = (out.to_owned(), out.to_owned());
    let ids = ["data-sales", "data-wide", "data-empty", "data-broken"];
    let strings = |m: slint::ModelRc<slint::SharedString>| m.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mut stages = load_chat("art-data", &["data"]);
    stages.extend::<Vec<Stage>>(vec![
        ("data cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            let sales = card(window, "data-sales").expect("sales");
            check(sales.label == "DATA" && sales.action == "Open table" && sales.rows_count == "120 rows", &format!("a table, its rows counted: {:?} {:?}", sales.action, sales.rows_count));
            // iOS: the header and the first row; true reads Yes, null —.
            check(strings(sales.head.clone()) == ["Region", "Q1", "Q2", "Q3", "Q4", "Audited", "Note"], &format!("its header: {:?}", strings(sales.head.clone())));
            check(strings(sales.first_row.clone()) == ["Nordics 0", "100", "120", "90", "150", "Yes", "—"], &format!("and its first row: {:?}", strings(sales.first_row.clone())));
            let wide = card(window, "data-wide").expect("wide");
            let head = strings(wide.head.clone());
            check(head.len() == 7 && head[6] == "+24", &format!("thirty columns show six and how many more: {head:?}"));
            let empty = card(window, "data-empty").expect("empty");
            check(empty.rows_count == "0 rows" && empty.first_row.row_count() == 0, &format!("an empty table: {:?}", empty.rows_count));
            let broken = card(window, "data-broken").expect("broken");
            check(broken.data_note == "Structured data unavailable" && broken.head.row_count() == 0 && broken.action.is_empty(), &format!("no columns, no table: {:?}", broken.data_note));
            app.focus_transcript();
            true
        })),
        ("data keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("data first card", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if shown.first().map(String::as_str) != Some("data-sales") && elapsed < Duration::from_secs(3) {
                if elapsed.as_millis() % 500 < 100 {
                    headless::press(slint::platform::Key::Home);
                }
                return false;
            }
            shot(&out, "artifacts-09-data");
            headless::press("j");
            headless::press("o");
            true
        })),
        ("data opens", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "report" {
                return elapsed > Duration::from_secs(2) && { check(false, &format!("O opens the table: overlay {:?}", window.get_overlay())); true };
            }
            let tables: Vec<usize> = window.global::<crate::ReportBridge>().get_blocks().iter().filter(|b| b.kind == "table").map(|b| b.rows.row_count()).collect();
            // The chart (bar: a row per category) and the grid (header and 120 rows).
            check(window.global::<crate::ReportBridge>().get_kind() == "DATA" && tables.contains(&121), &format!("the whole table in the report viewer: {tables:?}"));
            // The chart's first 30 categories as bars, then the grid.
            check(tables == [31, 121], &format!("with its chart first, a bar per category: {tables:?}"));
            shot(&out2, "artifacts-09b-data-open");
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("data closed", Box::new(|_, window, elapsed| {
            if !window.get_overlay().is_empty() && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(window.get_overlay().is_empty(), "Escape closes it");
            true
        })),
    ]);
    stages
}
