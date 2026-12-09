//! Verifies that `Engine` parses `/server-info`'s `module_manifest` + `modules`,
//! enforces safe legacy-Host fallback, and skips HTTP requests for disabled
//! modules (teams, stories, intentions, dashboards, goals, janitors, voice,
//! notifications, and artifacts/attention when minimal).

mod common;

use std::time::Duration;

use clarp_core::modules::ClarpModule;
use clarp_core::prefs;
use clarp_core::settings::Settings;
use common::{Driver, Host};
use serde_json::json;

#[test]
fn host_module_manifest_gates_optional_fetches_and_preserves_baseline() {
    let host = Host::start("modules-baseline");
    host.control(
        "/__control/modules",
        json!({
            "feature": true,
            "contract": 240,
            "modules": ["chats", "settings", "core", "updates", "notifications"]
        }),
    );

    let mut d = Driver::new(&host.base);
    d.connect();
    d.until("updates loaded", |e| {
        e.attention_count() == 1 && e.update_artifacts().len() == 4 && !e.updates_loading()
    });

    assert!(d.engine.host_modules().enforces_manifest());
    assert!(d.engine.module_enabled(ClarpModule::Updates));
    assert!(d.engine.module_enabled(ClarpModule::Notifications));
    assert!(!d.engine.module_enabled(ClarpModule::Teams));
    assert!(!d.engine.module_enabled(ClarpModule::Stories));
    assert!(!d.engine.module_enabled(ClarpModule::Intentions));
    assert!(!d.engine.module_enabled(ClarpModule::Dashboards));
    assert!(!d.engine.module_enabled(ClarpModule::Goals));
    assert!(!d.engine.module_enabled(ClarpModule::Janitors));
    assert!(!d.engine.module_enabled(ClarpModule::Voice));

    // Attempt disabled optional fetches alongside core host status + profile.
    d.engine.load_teams();
    d.engine.select_team("t1");
    d.engine.load_intentions();
    d.engine.load_dashboards();
    d.engine.load_stories();
    d.engine.load_voices("rachel");
    d.engine.load_agent_profile("rachel");
    d.engine.load_host_status();

    d.until("host status settled", |e| {
        !e.host_status_loading() && !e.diagnostics_health().is_empty()
    });
    d.until("profile settled", |e| {
        !e.profile_loading() && !e.profile_prompts_loading()
    });
    d.settle(Duration::from_millis(300));

    // Baseline and core routes ran.
    assert!(
        !host.requests("GET", "/attention").is_empty(),
        "updates enabled -> /attention fetched"
    );
    assert!(
        !host.requests("GET", "/background-jobs").is_empty(),
        "core -> /background-jobs fetched"
    );
    assert!(
        !host.requests("GET", "/diagnostics/health").is_empty(),
        "core -> /diagnostics/health fetched"
    );
    assert!(
        !host.requests("GET", "/notification-settings").is_empty(),
        "notifications enabled -> /notification-settings fetched"
    );
    let artifact_gets = host.requests("GET", "/artifacts");
    assert!(
        !artifact_gets.is_empty(),
        "updates enabled -> /artifacts fetched"
    );
    assert!(
        artifact_gets
            .iter()
            .all(|r| r["query"].get("type").and_then(|v| v.as_str()) != Some("story")),
        "stories disabled -> no /artifacts?type=story fetches: {artifact_gets:?}"
    );

    // Disabled optional routes were skipped completely.
    for path in [
        "/teams",
        "/teams/t1/messages",
        "/intentions",
        "/dashboards",
        "/task-plan",
        "/agent-heartbeat/status",
        "/voices",
        "/transcription-capabilities",
        "/tts/providers",
        "/clips/recoverable",
    ] {
        assert!(
            host.requests("GET", path).is_empty(),
            "disabled module must not fetch {path}"
        );
    }
}

#[test]
fn minimal_preset_skips_artifacts_attention_and_optional_routes_on_legacy_host() {
    let host = Host::start("modules-minimal");
    let mut settings = Settings::in_memory();
    prefs::set_text(&mut settings, "modulespreset", "minimal").unwrap();

    let mut d = Driver::with_settings(&host.base, settings);
    d.connect();
    // Wait past FIRST_UPDATES_DELAY (1.5s) so the post-connect UpdatesDue timer fires.
    d.settle(Duration::from_millis(1900));

    d.engine.load_updates();
    d.engine.load_teams();
    d.engine.load_intentions();
    d.engine.load_dashboards();
    d.engine.load_stories();
    d.engine.load_agent_profile("rachel");
    d.engine.load_host_status();

    d.until("core jobs and diagnostics ran", |e| {
        !e.host_status_loading() && !e.diagnostics_health().is_empty()
    });
    d.until("background jobs fetched", |_| {
        !host.requests("GET", "/background-jobs").is_empty()
    });
    d.settle(Duration::from_millis(300));

    for path in [
        "/attention",
        "/artifacts",
        "/teams",
        "/intentions",
        "/dashboards",
        "/task-plan",
        "/agent-heartbeat/status",
        "/notification-settings",
        "/transcription-capabilities",
        "/tts/providers",
        "/clips/recoverable",
    ] {
        assert!(
            host.requests("GET", path).is_empty(),
            "minimal preset must not fetch {path}"
        );
    }
}

#[test]
fn legacy_host_with_unadvertised_modules_falls_back_to_client_settings() {
    let host = Host::start("modules-legacy-fallback");
    // Top-level `modules` without `module_manifest` advertised must NOT disable modules.
    host.control(
        "/__control/modules",
        json!({
            "feature": false,
            "contract": null,
            "modules": ["chats"]
        }),
    );

    let mut d = Driver::new(&host.base);
    d.connect();
    assert!(!d.engine.host_modules().enforces_manifest());
    assert!(d.engine.module_enabled(ClarpModule::Teams));
    assert!(d.engine.module_enabled(ClarpModule::Goals));

    d.engine.load_teams();
    d.engine.load_agent_profile("rachel");
    d.until("teams and plan loaded", |e| {
        !e.teams().is_empty() && !e.profile_task_plan().is_empty()
    });

    assert!(!host.requests("GET", "/teams").is_empty());
    assert!(!host.requests("GET", "/task-plan").is_empty());
}

#[test]
fn disabled_features_ignore_live_sse_events_and_skip_refreshes() {
    let host = Host::start("modules-sse-filter");
    let mut settings = Settings::in_memory();
    prefs::set_text(&mut settings, "modulespreset", "minimal").unwrap();

    let mut d = Driver::with_settings(&host.base, settings);
    d.connect();
    d.settle(Duration::from_millis(300));

    // Emit SSE events belonging to disabled optional features.
    for ev in [
        json!({"type": "attention-updated"}),
        json!({"type": "artifact-updated", "artifact_id": "a1"}),
        json!({"type": "story-updated"}),
        json!({"type": "stories-updated"}),
        json!({"type": "intention-updated"}),
        json!({"type": "dashboard-updated", "dashboard_id": "d1"}),
        json!({"type": "audio", "session": "rachel", "url": "/clips/ignored.mp3"}),
        json!({"type": "notification-settings-changed", "events": [], "version": 42}),
    ] {
        host.control("/__control/event", ev);
    }

    d.settle(Duration::from_millis(500));

    // None of the disabled feature endpoints should have been triggered by SSE.
    for path in ["/attention", "/artifacts", "/intentions", "/dashboards", "/notification-settings"] {
        assert!(
            host.requests("GET", path).is_empty(),
            "dropped SSE event for disabled feature must not fetch {path}"
        );
    }
    assert!(
        !d.engine.is_sse_event_allowed("audio")
            && !d.engine.is_sse_event_allowed("attention-updated")
            && !d.engine.is_sse_event_allowed("intention-updated")
            && !d.engine.is_sse_event_allowed("dashboard-updated")
    );
}
