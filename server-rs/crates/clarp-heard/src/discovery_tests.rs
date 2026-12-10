use std::collections::HashSet;

use crate::{
    IntegrationProtocol, ProbeSignal, ReadinessTier, ServiceCategory, SignalKind,
    TOP_25_STT_SERVICES, find_service, openai_compatible_services, rank_discovered_providers,
    services_by_category,
};

#[test]
fn registry_covers_all_required_top_25_services_with_unique_ids() {
    assert!(TOP_25_STT_SERVICES.len() >= 25);
    let mut ids = HashSet::new();
    for spec in TOP_25_STT_SERVICES {
        assert!(
            ids.insert(spec.id),
            "duplicate STT service id in registry: {}",
            spec.id
        );
        assert!(!spec.name.is_empty());
        assert!(!spec.default_model.is_empty());
    }

    let required = [
        // Local dictation apps & engines
        "superwhisper",
        "macwhisper",
        "voiceink",
        "whispering",
        "handy",
        "spokenly",
        "wispr-flow",
        "aqua-voice",
        "whisper-cpp",
        "mlx-whisper",
        "faster-whisper",
        "cohere-transcribe",
        "speaches",
        "hyprwhspr",
        "sherpa-onnx",
        "localai",
        "apple-speech-analyzer",
        // Cloud STT APIs
        "openai",
        "groq",
        "elevenlabs",
        "deepgram",
        "cartesia",
        "google-chirp",
        "fireworks",
        "mistral-voxtral",
        "assemblyai",
        "soniox",
        "gladia",
        "speechmatics",
        "azure-speech",
        "aws-transcribe",
    ];
    for id in required {
        assert!(find_service(id).is_some(), "missing required service: {id}");
    }

    let openai_compat_ids: HashSet<&str> = openai_compatible_services().map(|s| s.id).collect();
    for id in [
        "openai",
        "groq",
        "fireworks",
        "mistral-voxtral",
        "speaches",
        "whisper-cpp",
        "localai",
    ] {
        assert!(
            openai_compat_ids.contains(id),
            "{id} must be marked OpenAiCompatible"
        );
    }
    assert!(services_by_category(ServiceCategory::CloudApi).count() >= 14);
    assert!(services_by_category(ServiceCategory::LocalEngine).count() >= 8);
    assert!(services_by_category(ServiceCategory::LocalDictationApp).count() >= 8);
}

#[test]
fn empty_signals_recommends_one_click_local_install() {
    let report = rank_discovered_providers(&[]);
    assert_eq!(report.catalog_size, TOP_25_STT_SERVICES.len());
    assert_eq!(report.detected_count, 0);
    assert_eq!(report.ready_count, 0);
    let rec = report
        .recommended
        .expect("should recommend 1-click local install");
    assert_eq!(rec.id, "faster-whisper");
    assert_eq!(rec.tier, ReadinessTier::OneClickLocalInstall);
    assert!(report.providers[0].recommended);
    assert_eq!(
        report.providers.iter().filter(|p| p.recommended).count(),
        1
    );
}

#[test]
fn os_native_beats_one_click_install_when_nothing_else_ready() {
    let report = rank_discovered_providers(&[ProbeSignal::present(
        "apple-speech-analyzer",
        SignalKind::OsNativeAvailable,
        "os:macos_speech_analyzer",
    )]);
    let rec = report.recommended.expect("recommended");
    assert_eq!(rec.id, "apple-speech-analyzer");
    assert_eq!(rec.tier, ReadinessTier::OsNativeFallback);
    assert_eq!(report.ready_count, 1);
}

#[test]
fn cloud_api_key_beats_os_native_and_one_click_install() {
    let report = rank_discovered_providers(&[
        ProbeSignal::present(
            "apple-speech-analyzer",
            SignalKind::OsNativeAvailable,
            "os:macos_speech_analyzer",
        ),
        ProbeSignal::present("groq", SignalKind::CloudApiKeyPresent, "env:GROQ_API_KEY"),
        ProbeSignal::present(
            "assemblyai",
            SignalKind::CloudApiKeyPresent,
            "env:ASSEMBLYAI_API_KEY",
        ),
    ]);
    let rec = report.recommended.expect("recommended");
    assert_eq!(rec.id, "groq");
    assert_eq!(rec.tier, ReadinessTier::CloudConfigured);
    assert_eq!(rec.protocol, IntegrationProtocol::OpenAiCompatible);
    assert_eq!(rec.source_hints, vec!["env:GROQ_API_KEY".to_string()]);
}

#[test]
fn local_models_and_servers_beat_cloud_api_keys() {
    let report = rank_discovered_providers(&[
        ProbeSignal::present(
            "elevenlabs",
            SignalKind::CloudApiKeyPresent,
            "owner_config:[elevenlabs].api_key",
        ),
        ProbeSignal::present(
            "openai",
            SignalKind::CloudApiKeyPresent,
            "env:OPENAI_API_KEY",
        ),
        ProbeSignal::present(
            "superwhisper",
            SignalKind::DesktopAppInstalled,
            "app:/Applications/Superwhisper.app",
        ),
        ProbeSignal::present(
            "superwhisper",
            SignalKind::LocalModelCache,
            "models:~/Documents/superwhisper/models",
        ),
    ]);
    let rec = report.recommended.expect("recommended");
    assert_eq!(rec.id, "superwhisper");
    assert_eq!(rec.tier, ReadinessTier::LocalReady);
    assert_eq!(
        rec.source_hints,
        vec![
            "app:/Applications/Superwhisper.app".to_string(),
            "models:~/Documents/superwhisper/models".to_string(),
        ]
    );
}

#[test]
fn managed_local_model_and_local_server_outrank_standalone_dictation_apps() {
    let report = rank_discovered_providers(&[
        ProbeSignal::present(
            "superwhisper",
            SignalKind::DesktopAppInstalled,
            "app:/Applications/Superwhisper.app",
        ),
        ProbeSignal::present(
            "speaches",
            SignalKind::LocalServerRunning,
            "env:SPEACHES_BASE_URL",
        ),
        ProbeSignal::present(
            "faster-whisper",
            SignalKind::ManagedLocalModel,
            "host:own_worker",
        ),
    ]);
    let rec = report.recommended.expect("recommended");
    assert_eq!(rec.id, "faster-whisper");
    assert_eq!(rec.tier, ReadinessTier::LocalReady);

    let speaches_idx = report
        .providers
        .iter()
        .position(|p| p.id == "speaches")
        .expect("speaches present");
    let superwhisper_idx = report
        .providers
        .iter()
        .position(|p| p.id == "superwhisper")
        .expect("superwhisper present");
    assert!(speaches_idx < superwhisper_idx);
}

#[test]
fn ranking_is_deterministic_idempotent_and_ignores_absent_or_unknown_signals() {
    let signals_a = vec![
        ProbeSignal::absent(
            "faster-whisper",
            SignalKind::ManagedLocalModel,
            "host:absent",
        ),
        ProbeSignal::present("unknown-stt-xyz", SignalKind::LocalBinaryInstalled, "path:x"),
        ProbeSignal::present("groq", SignalKind::CloudApiKeyPresent, "env:GROQ_API_KEY"),
        ProbeSignal::present("groq", SignalKind::CloudApiKeyPresent, "env:GROQ_API_KEY"),
        ProbeSignal::present(
            "openai",
            SignalKind::CloudApiKeyPresent,
            "env:OPENAI_API_KEY",
        ),
    ];
    let mut signals_b = signals_a.clone();
    signals_b.reverse();

    let report_a = rank_discovered_providers(&signals_a);
    let report_b = rank_discovered_providers(&signals_b);
    assert_eq!(report_a, report_b);

    let rec = report_a.recommended.expect("recommended");
    assert_eq!(rec.id, "openai");
    assert_eq!(report_a.detected_count, 2);
    let groq = report_a
        .providers
        .iter()
        .find(|p| p.id == "groq")
        .expect("groq");
    assert_eq!(groq.source_hints.len(), 1);
    assert_eq!(groq.signal_kinds.len(), 1);
}

#[test]
fn deepgram_catalog_lists_nova_3_and_nova_3_general() {
    let dg = find_service("deepgram").expect("deepgram in catalog");
    assert_eq!(dg.default_model, "nova-3");
    assert_eq!(dg.clarp_engine_id, Some("deepgram:nova-3"));
    assert!(dg.alternate_models.contains(&"nova-3-general"));
}
