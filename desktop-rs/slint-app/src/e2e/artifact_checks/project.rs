use super::*;

// ---- release

pub(super) fn release_stages(out: &str) -> Vec<Stage> {
    let (out, out2) = (out.to_owned(), out.to_owned());
    let ids = ["rel-ready", "rel-failed", "rel-active"];
    let mut stages = load_chat("art-release", &["release"]);
    stages.extend::<Vec<Stage>>(vec![
        ("release cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            let ready = card(window, "rel-ready").expect("ready");
            check(ready.label == "RELEASE" && ready.revision == "2.4.0" && ready.release_state == "ready" && ready.action == "Open release", &format!("a release, its version and state: {:?} {:?} {:?}", ready.revision, ready.release_state, ready.action));
            let failed = card(window, "rel-failed").expect("failed");
            check(failed.revision == "deadbeef" && failed.release_state == "failed", &format!("without a version, its commit: {:?} {:?}", failed.revision, failed.release_state));
            let active = card(window, "rel-active").expect("active");
            check(active.revision == "Unknown revision" && active.release_state == "active", &format!("without either, iOS's Unknown revision: {:?}", active.revision));
            app.focus_transcript();
            true
        })),
        ("release keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("release first card", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if shown.first().map(String::as_str) != Some("rel-ready") && elapsed < Duration::from_secs(3) {
                if elapsed.as_millis() % 500 < 100 {
                    headless::press(slint::platform::Key::Home);
                }
                return false;
            }
            shot(&out, "artifacts-13-release");
            headless::press("j");
            headless::press("o");
            true
        })),
        ("release opens", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "report" {
                return elapsed > Duration::from_secs(2) && { check(false, &format!("O opens the release: overlay {:?}", window.get_overlay())); true };
            }
            let blocks: Vec<crate::MessageBlock> = window.global::<crate::ReportBridge>().get_blocks().iter().collect();
            // iOS's detail: version, build, revision, repository, then the notes and a link.
            let facts = blocks.iter().find(|b| b.kind == "table").map(|b| b.rows.row_count()).unwrap_or(0);
            check(window.global::<crate::ReportBridge>().get_kind() == "RELEASE" && facts == 5, &format!("the release in the report viewer, its facts in a table: {:?} {facts} rows", window.global::<crate::ReportBridge>().get_kind()));
            let body = crate::artifacts_view::detail(&app_now(), "rel-ready").map(|d| clarp_core::json::string(&d, "body")).unwrap_or_default();
            check(blocks.iter().any(|b| b.kind == "heading") && body.contains("Every artifact type embedded") && body.contains("[Open source](https://github.com/example/clarp/releases/2.4.0)"), &format!("with its notes and a link to its source: {body:?}"));
            shot(&out2, "artifacts-13b-release-open");
            headless::press(slint::platform::Key::Escape);
            true
        })),
        ("release closed", Box::new(|_, window, elapsed| {
            if !window.get_overlay().is_empty() && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(window.get_overlay().is_empty(), "Escape closes it");
            true
        })),
    ]);
    stages
}

// ---- directory

pub(super) fn directory_stages(out: &str) -> Vec<Stage> {
    let out = out.to_owned();
    let ids = ["dir-out", "dir-home", "dir-escape", "dir-link"];
    // The agent works in the check's scratch folder, which has build/out.
    let folder = std::env::var("CLARP_TEST_HOST_LOG").ok().and_then(|l| std::path::Path::new(&l).parent().map(|p| p.to_path_buf())).unwrap_or_default();
    let made = std::fs::create_dir_all(folder.join("build/out"));
    // A link inside the agent's folder to a folder outside it.
    let outside = std::fs::create_dir_all(folder.join("elsewhere")).and_then(|()| std::os::unix::fs::symlink("/usr", folder.join("build/outside")));
    let workspace = folder.to_string_lossy().into_owned();
    let workspace2 = workspace.clone();
    let mut stages: Vec<Stage> = vec![
        ("load", Box::new(move |app, _, _| {
            if app.engine.borrow().connection_state() != "live" {
                return false;
            }
            check(made.is_ok() && outside.is_ok(), "the agent's folder has build/out, and a link out of it");
            let loaded = control("/__control/artifact-chat", &json!({"session": "art-directory", "types": ["directory"], "cwd": workspace}));
            check(loaded.is_ok(), "the Host takes a chat of directories");
            // Its folders open only when this desktop shares the Host's files.
            if !app.engine.borrow().shared_filesystem() {
                app.engine.borrow_mut().set_shared_filesystem(true);
            }
            true
        })),
        ("open", Box::new(|app, _, _| {
            if app.engine.borrow().roster().find("art-directory").is_none() {
                return false;
            }
            app.engine.borrow_mut().select("art-directory");
            crate::pump();
            true
        })),
    ];
    stages.extend::<Vec<Stage>>(vec![
        ("directory cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            let dir = card(window, "dir-out").expect("out");
            check(dir.label == "DIRECTORY" && dir.repo == "build/out" && dir.action == "Open folder", &format!("a folder, its path, and it opens: {:?} {:?}", dir.repo, dir.action));
            let escape = card(window, "dir-escape").expect("escape");
            check(escape.action.is_empty() && escape.status_text.is_empty() && escape.file_info == "Folder unavailable", &format!("a path out of its root never opens: {:?} {:?}", escape.action, escape.file_info));
            app.focus_transcript();
            true
        })),
        ("directory keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("directory first card", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if shown.first().map(String::as_str) != Some("dir-out") && elapsed < Duration::from_secs(3) {
                if elapsed.as_millis() % 500 < 100 {
                    headless::press(slint::platform::Key::Home);
                }
                return false;
            }
            shot(&out, "artifacts-14-directory");
            headless::press("j");
            headless::press("o");
            true
        })),
        ("directory opens", Box::new(move |app, window, elapsed| {
            let expected = std::fs::canonicalize(std::path::Path::new(&workspace2).join("build/out")).map(|p| format!("file://{}", p.display())).unwrap_or_default();
            if !opened().contains(&expected) {
                return elapsed > Duration::from_secs(3) && { check(false, &format!("O opens the folder in the file manager: want {expected}, got {:?}", opened())); true };
            }
            check(true, "O opens the folder in the file manager");
            // A link that leads out of the agent's folder is not followed.
            let before = opened().len();
            window.global::<ArtifactBridge>().invoke_open("dir-link".into());
            check(opened().len() == before && !opened().iter().any(|u| u == "file:///usr"), &format!("a link out of the agent's folder does not open: {:?}", opened().last()));
            // Not shared: the folder is on the Host, and the card says so.
            app.engine.borrow_mut().set_shared_filesystem(false);
            window.global::<ArtifactBridge>().invoke_open("dir-out".into());
            true
        })),
        ("directory remote", Box::new(|_, window, elapsed| {
            let said = card(window, "dir-out").map(|c| c.status_text.to_string()).unwrap_or_default();
            if !said.starts_with("On the Host") {
                return elapsed > Duration::from_secs(2) && { check(false, &format!("a Host that does not share its files: the card says where the folder is: {said:?}")); true };
            }
            check(said.contains("build/out"), &format!("a Host that does not share its files: the card says where the folder is: {said:?}"));
            true
        })),
    ]);
    stages
}

// ---- workflow_run

pub(super) fn workflow_stages(out: &str) -> Vec<Stage> {
    let out = out.to_owned();
    let ids = ["wf-ci", "wf-queued", "wf-done", "wf-failed"];
    let mut stages = load_chat("art-workflow", &["workflow_run"]);
    stages.extend::<Vec<Stage>>(vec![
        ("workflow cards", Box::new(move |app, window, elapsed| {
            if !placed(window, &ids, elapsed) {
                return false;
            }
            let ci = card(window, "wf-ci").expect("ci");
            check(ci.label == "WORKFLOW RUN" && ci.progress_count == "3/8" && (ci.progress_value - 0.375).abs() < 0.01, &format!("a run's progress: {:?} {}", ci.progress_count, ci.progress_value));
            check(ci.current.starts_with("Run the headless checks") && ci.action == "Open in GitHub" && ci.repo == "CI · run 901", &format!("its step, workflow and run, and it opens: {:?} {:?} {:?}", ci.current, ci.repo, ci.action));
            let queued = card(window, "wf-queued").expect("queued");
            check(queued.progress_value < -1.5 && queued.progress_count.is_empty(), &format!("under way without a count: indeterminate {}", queued.progress_value));
            let failed = card(window, "wf-failed").expect("failed");
            check(failed.failed && failed.outcome == "failure", &format!("a failed run is marked: {:?}", failed.outcome));
            app.focus_transcript();
            true
        })),
        ("workflow keyboard", Box::new(|_, _, _| {
            if !report().transcript_focused {
                return false;
            }
            headless::press(slint::platform::Key::Home);
            true
        })),
        ("workflow first card", Box::new(move |app, _, elapsed| {
            let shown = crate::artifacts_view::on_screen(app);
            if shown.first().map(String::as_str) != Some("wf-ci") && elapsed < Duration::from_secs(3) {
                if elapsed.as_millis() % 500 < 100 {
                    headless::press(slint::platform::Key::Home);
                }
                return false;
            }
            shot(&out, "artifacts-15-workflow");
            headless::press("j");
            headless::press("o");
            true
        })),
        ("workflow opens", Box::new(|_, _, elapsed| {
            let url = "https://github.com/example/clarp/actions/runs/901".to_owned();
            if !opened().contains(&url) {
                return elapsed > Duration::from_secs(3) && { check(false, &format!("O opens the run on GitHub: {:?}", opened())); true };
            }
            check(true, "O opens the run on GitHub");
            true
        })),
    ]);
    stages
}
