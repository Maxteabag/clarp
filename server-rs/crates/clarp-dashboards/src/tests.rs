use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use crate::discover::{extract_html_title, parse_manifest_json, prettify_id};
use crate::payload::{self, Ran};
use crate::{ActionRequest, ErrorKind, discover_all, find_one, requested_id, store, valid_id};

fn scratch() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "clarp-dashboards-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn validates_ids_and_prettifies_names() {
    assert!(valid_id("homelab"));
    assert!(valid_id("my-dashboard_2"));
    assert!(!valid_id(""));
    assert!(!valid_id("../etc"));
    assert!(!valid_id("BadCase"));
    assert!(!valid_id("has/slash"));
    assert_eq!(prettify_id("homelab-gpu_stats"), "Homelab Gpu Stats");
    assert_eq!(requested_id(" Ops ", "bad").unwrap(), "ops");
    assert_eq!(requested_id("../x", "bad").unwrap_err().kind(), ErrorKind::BadRequest);
}

#[test]
fn extracts_html_title() {
    assert_eq!(
        extract_html_title("<html><head><TITLE>My Ops</TITLE></head></html>"),
        Some("My Ops".to_string())
    );
    assert_eq!(extract_html_title("<h1>No Title</h1>"), None);
}

#[test]
fn parses_shorthand_native_spec_json() {
    let raw = br#"{"title":"Ops","blocks":[{"type":"metrics","items":[]}]}"#;
    let manifest = parse_manifest_json(raw);
    assert_eq!(manifest.title.as_deref(), Some("Ops"));
    assert_eq!(manifest.kind.as_deref(), Some("native"));
    assert!(manifest.spec.is_some());
}

#[test]
fn the_three_forms_are_found_in_order_and_a_folder_wins() {
    let root = scratch();
    std::fs::write(root.join("b-page.html"), "<title>Bee</title>").unwrap();
    std::fs::write(root.join("a-spec.json"), r#"{"order": 5, "blocks": []}"#).unwrap();
    std::fs::create_dir_all(root.join("a-spec")).unwrap();
    std::fs::write(root.join("a-spec/index.html"), "<title>Folder</title>").unwrap();
    std::fs::write(root.join(".hidden.html"), "x").unwrap();
    std::fs::create_dir_all(root.join("empty")).unwrap();
    let found = discover_all(&root);
    let ids: Vec<&str> = found.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids, ["a-spec", "b-page"]);
    let listed = payload::list(&root, &found);
    assert_eq!(listed["dashboards"][0]["title"], "Folder");
    assert_eq!(listed["dashboards"][0]["kind"], "html");
    assert_eq!(listed["dashboards"][1]["title"], "Bee");
    assert_eq!(listed["dashboards"][1]["icon"], "globe");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_upsert_writes_a_folder_and_a_delete_removes_every_form() {
    let root = scratch();
    std::fs::write(root.join("ops.html"), "old").unwrap();
    let req = store::parse_upsert(br#"{"html": "<p>hi</p>", "command": "  "}"#).unwrap();
    store::upsert(&root, "ops", req).unwrap();
    assert!(!root.join("ops.html").exists());
    let found = find_one(&root, "ops").unwrap();
    assert_eq!(found.manifest.title.as_deref(), Some("Ops"));
    assert_eq!(found.manifest.command, None);
    let body = payload::dashboard(&root, found, None);
    assert_eq!(body["html"], "<p>hi</p>");
    assert_eq!(body["kind"], "html");
    assert_eq!(body["has_command"], false);

    assert_eq!(
        store::parse_upsert(b"nope").unwrap_err().kind(),
        ErrorKind::BadRequest
    );
    store::delete(&root, "ops").unwrap();
    assert_eq!(store::delete(&root, "ops").unwrap_err().kind(), ErrorKind::NotFound);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn a_command_s_output_becomes_the_spec_or_the_error() {
    let root = scratch();
    let req = store::parse_upsert(br#"{"spec": {"blocks": []}, "command": "gen"}"#).unwrap();
    store::upsert(&root, "live", req).unwrap();
    let found = || find_one(&root, "live").unwrap();
    let ran = |stdout: &str, stderr: &str, ok| Some(Ok(Ran {
        stdout: stdout.into(),
        stderr: stderr.into(),
        ok,
    }));
    let body = payload::dashboard(&root, found(), ran(r#"{"x":1}"#, "", true));
    assert_eq!(body["spec"], json!({"x": 1}));
    assert_eq!(body["command"], "gen");
    let body = payload::dashboard(&root, found(), ran("nope", "warn", true));
    assert!(body["error"].as_str().unwrap().ends_with(" (warn)"));
    let body = payload::dashboard(&root, found(), ran("", "", false));
    assert_eq!(body["error"], "dashboard command exited with non-zero status");
    let body = payload::dashboard(&root, found(), Some(Err("timed out".into())));
    assert_eq!(body["error"], "timed out");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_action_says_what_its_command_said() {
    let req = ActionRequest {
        action: "go".into(),
        payload: json!({}),
    };
    assert_eq!(payload::acknowledged(&req)["ok"], true);
    let ok = payload::action(&req, Ran { stdout: " ".into(), stderr: String::new(), ok: true });
    assert_eq!(ok["message"], "Ran go");
    let failed = payload::action(&req, Ran { stdout: String::new(), stderr: String::new(), ok: false });
    assert_eq!(failed["message"], "Action go failed");
}

#[test]
fn an_asset_never_leaves_its_folder() {
    let root = scratch();
    std::fs::create_dir_all(root.join("d/img")).unwrap();
    std::fs::write(root.join("d/img/a.png"), b"png").unwrap();
    std::fs::write(root.join("secret"), b"s").unwrap();
    let file = store::asset(&root, "d", "/img/a.png").unwrap();
    assert_eq!(crate::discover::content_type_for(&file), "image/png");
    assert_eq!(store::asset(&root, "d", "../secret").unwrap_err().kind(), ErrorKind::BadRequest);
    assert_eq!(store::asset(&root, "d", "").unwrap_err().kind(), ErrorKind::BadRequest);
    assert_eq!(store::asset(&root, "d", "img").unwrap_err().kind(), ErrorKind::Forbidden);
    assert_eq!(store::asset(&root, "d", "no.png").unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(store::asset(&root, "none", "a").unwrap_err().kind(), ErrorKind::NotFound);
    std::fs::remove_dir_all(&root).unwrap();
}
