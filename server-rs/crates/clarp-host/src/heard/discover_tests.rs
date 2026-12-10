use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::routing::get;
use clarp_heard::{ReadinessTier, SignalKind, TOP_25_STT_SERVICES};
use toml::Table;
use tower::ServiceExt as _;

use super::*;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "clarp-discover-test-{label}-{}-{}",
            std::process::id(),
            crate::ids::hex(6)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn empty_ctx(root: &TempRoot) -> ProbeContext {
    let home = root.path().join("home");
    let bin = root.path().join("bin");
    let apps = root.path().join("fsroot");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(&apps).unwrap();
    ProbeContext {
        home_dir: Some(home),
        path_dirs: vec![bin],
        apps_root: apps,
        is_macos: false,
        has_own_worker: false,
        managed_models: Vec::new(),
        owner_table: None,
        env_lookup: Box::new(|_| None),
    }
}

#[cfg(unix)]
fn write_executable(path: &Path) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, b"#!/bin/sh\n").unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

#[test]
fn detects_superwhisper_macos_bundle_models_and_whisper_cpp_without_secrets() {
    let root = TempRoot::new("local-apps");
    let mut ctx = empty_ctx(&root);
    ctx.is_macos = true;

    let home = ctx.home_dir.clone().unwrap();
    fs::create_dir_all(ctx.apps_root.join("Applications/Superwhisper.app")).unwrap();
    let sw_models = home.join("Documents/superwhisper/models");
    fs::create_dir_all(&sw_models).unwrap();
    fs::write(sw_models.join("ultra-v3-turbo.bin"), b"weights").unwrap();

    let whisper_cache = home.join(".cache/whisper");
    fs::create_dir_all(&whisper_cache).unwrap();
    fs::write(whisper_cache.join("ggml-small.en.bin"), b"weights").unwrap();
    #[cfg(unix)]
    write_executable(&ctx.path_dirs[0].join("whisper-cli"));

    let mut env = HashMap::new();
    env.insert(
        "OPENAI_API_KEY".to_string(),
        "sk-live-SUPERSECRET-DO-NOT-LEAK".to_string(),
    );
    ctx.env_lookup = Box::new(move |k| env.get(k).cloned());

    let started = Instant::now();
    let report = discover_from_context(&ctx);
    assert!(
        started.elapsed().as_millis() < 50,
        "read-only probe must complete under 50ms"
    );

    assert_eq!(report.catalog_size, TOP_25_STT_SERVICES.len());
    let rec = report.recommended.as_ref().expect("recommended provider");
    assert_eq!(rec.id, "whisper-cpp");
    assert_eq!(rec.tier, ReadinessTier::LocalReady);

    let superwhisper = report
        .providers
        .iter()
        .find(|p| p.id == "superwhisper")
        .unwrap();
    assert!(superwhisper.detected);
    assert!(superwhisper.ready);
    assert!(superwhisper.signal_kinds.contains(&SignalKind::DesktopAppInstalled));
    assert!(superwhisper.signal_kinds.contains(&SignalKind::LocalModelCache));

    let openai = report.providers.iter().find(|p| p.id == "openai").unwrap();
    assert!(openai.detected);
    assert_eq!(openai.tier, ReadinessTier::CloudConfigured);
    assert_eq!(openai.source_hints, vec!["env:OPENAI_API_KEY".to_string()]);

    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains("sk-live-SUPERSECRET-DO-NOT-LEAK"));
}

#[test]
fn detects_owner_config_cloud_keys_and_never_leaks_values() {
    let root = TempRoot::new("owner-config");
    let mut ctx = empty_ctx(&root);
    let table: Table = r#"
[elevenlabs]
api_key = "el-secret-token-value-12345"

[groq]
api_key = "gsk-secret-token-value-67890"
"#
    .parse()
    .unwrap();
    ctx.owner_table = Some(Arc::new(table));

    let report = discover_from_context(&ctx);
    let rec = report.recommended.as_ref().expect("recommended");
    assert_eq!(rec.id, "elevenlabs");
    assert_eq!(rec.tier, ReadinessTier::CloudConfigured);
    assert_eq!(
        rec.source_hints,
        vec!["owner_config:[elevenlabs].api_key".to_string()]
    );

    let groq = report.providers.iter().find(|p| p.id == "groq").unwrap();
    assert!(groq.ready);
    assert_eq!(
        groq.source_hints,
        vec!["owner_config:[groq].api_key".to_string()]
    );

    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains("el-secret-token-value-12345"));
    assert!(!serialized.contains("gsk-secret-token-value-67890"));
}

#[test]
fn empty_linux_machine_recommends_one_click_faster_whisper_while_macos_uses_apple_fallback() {
    let root = TempRoot::new("fallbacks");
    let linux_ctx = empty_ctx(&root);
    let linux_report = discover_from_context(&linux_ctx);
    assert_eq!(
        linux_report.recommended.as_ref().map(|r| (r.id.as_str(), r.tier)),
        Some(("faster-whisper", ReadinessTier::OneClickLocalInstall))
    );

    let mut mac_ctx = empty_ctx(&root);
    mac_ctx.is_macos = true;
    let mac_report = discover_from_context(&mac_ctx);
    assert_eq!(
        mac_report.recommended.as_ref().map(|r| (r.id.as_str(), r.tier)),
        Some(("apple-speech-analyzer", ReadinessTier::OsNativeFallback))
    );
}

#[tokio::test]
async fn discovery_http_json_endpoint_serves_ranked_report() {
    let root = TempRoot::new("http-route");
    let mut ctx = empty_ctx(&root);
    ctx.has_own_worker = true;
    ctx.managed_models = vec!["cohere-transcribe:2b".to_string()];
    let report = discover_from_context(&ctx);

    let app = Router::new().route(
        "/transcription/discover",
        get(move || {
            let report = report.clone();
            async move { Json(report) }
        }),
    );

    let response = app
        .oneshot(
            Request::builder()
                .uri("/transcription/discover")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let parsed: DiscoveryReport = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed.catalog_size, TOP_25_STT_SERVICES.len());
    assert_eq!(
        parsed.recommended.as_ref().map(|r| r.id.as_str()),
        Some("faster-whisper")
    );
    assert_eq!(parsed.ready_count, 2);
}

#[test]
fn detects_google_gemini_transcribe_from_yaml_and_never_leaks_key() {
    let root = TempRoot::new("gemini-yaml");
    let ctx = empty_ctx(&root);
    let home = ctx.home_dir.clone().unwrap();
    let cfg_dir = home.join(".config/gemini-api");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("config.yaml"),
        "api_key: \"AIza-SUPER-SECRET-GEMINI-KEY\"\n",
    )
    .unwrap();

    let report = discover_from_context(&ctx);
    let gemini = report
        .providers
        .iter()
        .find(|p| p.id == "google-gemini-transcribe")
        .unwrap();
    assert!(gemini.detected);
    assert!(gemini.ready);
    assert_eq!(gemini.tier, ReadinessTier::CloudConfigured);
    assert_eq!(
        gemini.clarp_engine_id.as_deref(),
        Some("google:gemini-transcribe-1")
    );
    assert!(
        gemini
            .source_hints
            .contains(&"config:~/.config/gemini-api/config.yaml".to_string())
    );
    let serialized = serde_json::to_string(&report).unwrap();
    assert!(!serialized.contains("AIza-SUPER-SECRET-GEMINI-KEY"));
}
