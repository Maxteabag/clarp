use clarp_core::modules::{
    self, ClarpModule, ENABLED_KEY, HostModuleManifest, MODULE_MANIFEST_FEATURE, ModulePreset,
    PRESET_KEY, any_host_supports, client_enabled_modules, client_preset, host_supports,
    module_enabled, module_enabled_any_host, needs_artifacts_and_attention_feed,
    needs_artifacts_and_attention_feed_any_host, needs_transcription_capabilities,
};
use clarp_core::prefs;
use clarp_core::settings::Settings;
use serde_json::json;

#[test]
fn canonical_module_ids_keys_and_aliases_cover_all_modules() {
    assert_eq!(ClarpModule::ALL.len(), 20);
    let expected = [
        (ClarpModule::Chats, "chats", "chats"),
        (ClarpModule::Settings, "settings", "settings"),
        (ClarpModule::Core, "core", "core"),
        (ClarpModule::Updates, "updates", "updates"),
        (ClarpModule::Notifications, "notifications", "notifications"),
        (ClarpModule::Organization, "organization", "organization"),
        (ClarpModule::Voice, "voice", "voice"),
        (ClarpModule::Calls, "calls", "calls"),
        (ClarpModule::Oracle, "oracle", "oracle"),
        (ClarpModule::Meetings, "meetings", "meetings"),
        (ClarpModule::Teams, "teams", "teams"),
        (ClarpModule::Stories, "stories", "stories"),
        (ClarpModule::Dashboards, "dashboards", "dashboards"),
        (ClarpModule::Goals, "goals", "goals"),
        (ClarpModule::Intentions, "intentions", "intentions"),
        (ClarpModule::Janitors, "janitors", "janitors"),
        (ClarpModule::Podcasts, "podcasts", "podcasts"),
        (ClarpModule::CarMode, "carMode", "car_mode"),
        (ClarpModule::Watch, "watch", "watch"),
        (ClarpModule::Flic, "flic", "flic"),
    ];
    for (module, id, host_key) in expected {
        assert_eq!(module.as_str(), id);
        assert_eq!(module.host_key(), host_key);
        assert_eq!(ClarpModule::parse(id), Some(module));
        assert_eq!(ClarpModule::parse(host_key), Some(module));
    }
    assert_eq!(ClarpModule::parse("CAR_MODE"), Some(ClarpModule::CarMode));
    assert_eq!(ClarpModule::parse("carmode"), Some(ClarpModule::CarMode));
    assert_eq!(ClarpModule::parse("meeting"), Some(ClarpModule::Meetings));
    assert_eq!(ClarpModule::parse("MEETINGS"), Some(ClarpModule::Meetings));
    assert_eq!(ClarpModule::parse("org"), Some(ClarpModule::Organization));
    assert_eq!(ClarpModule::parse("ORGANIZATION"), Some(ClarpModule::Organization));
    assert_eq!(ClarpModule::Organization.label(), "Organization");
    assert_eq!(ClarpModule::parse("unknown"), None);
    assert_eq!(ClarpModule::parse("   "), None);
}

#[test]
fn presets_match_standard_minimal_and_full_profiles() {
    assert_eq!(ModulePreset::baseline(), ModulePreset::Standard);
    // Standard baseline: Chats + Settings + Core + Updates + Notifications + Organization.
    for &module in ClarpModule::ALL {
        let in_standard = matches!(
            module,
            ClarpModule::Chats
                | ClarpModule::Settings
                | ClarpModule::Core
                | ClarpModule::Updates
                | ClarpModule::Notifications
                | ClarpModule::Organization
        );
        assert_eq!(
            ModulePreset::Standard.includes(module),
            in_standard,
            "standard: {module:?}"
        );
        assert_eq!(
            ModulePreset::Minimal.includes(module),
            module.is_core(),
            "minimal: {module:?}"
        );
        assert!(ModulePreset::Full.includes(module), "full: {module:?}");
    }
    assert_eq!(ModulePreset::Standard.modules().len(), 6);
    assert_eq!(ModulePreset::Minimal.modules().len(), 3);
    assert_eq!(ModulePreset::Full.modules().len(), 20);
}

#[test]
fn prefs_registry_exposes_modules_preset_and_round_trips() {
    let spec = prefs::find("modulespreset").expect("modulespreset is registered");
    assert_eq!(spec.key, PRESET_KEY);
    assert_eq!(
        prefs::find("feature preset").map(|s| s.name),
        Some("modulespreset")
    );
    assert_eq!(
        prefs::find("module preset").map(|s| s.name),
        Some("modulespreset")
    );

    let mut settings = Settings::in_memory();
    assert_eq!(prefs::choice_of(&settings, "modulespreset"), "full");
    assert_eq!(client_preset(&settings), ModulePreset::Full);

    prefs::set_text(&mut settings, "modulespreset", "standard").unwrap();
    assert_eq!(prefs::choice_of(&settings, "modulespreset"), "standard");
    assert_eq!(client_preset(&settings), ModulePreset::Standard);
    assert!(module_enabled(&settings, None, ClarpModule::Updates));
    assert!(module_enabled(&settings, None, ClarpModule::Notifications));
    assert!(module_enabled(&settings, None, ClarpModule::Organization));
    assert!(!module_enabled(&settings, None, ClarpModule::Teams));
    assert!(!module_enabled(&settings, None, ClarpModule::Stories));
    assert!(!module_enabled(&settings, None, ClarpModule::Dashboards));
    assert!(!module_enabled(&settings, None, ClarpModule::Intentions));
    assert!(!module_enabled(&settings, None, ClarpModule::Goals));
    assert!(!module_enabled(&settings, None, ClarpModule::Janitors));
    assert!(!module_enabled(&settings, None, ClarpModule::Voice));

    prefs::set_text(&mut settings, "modulespreset", "minimal").unwrap();
    assert_eq!(client_preset(&settings), ModulePreset::Minimal);
    assert!(module_enabled(&settings, None, ClarpModule::Chats));
    assert!(module_enabled(&settings, None, ClarpModule::Settings));
    assert!(module_enabled(&settings, None, ClarpModule::Core));
    assert!(!module_enabled(&settings, None, ClarpModule::Updates));
    assert!(!module_enabled(&settings, None, ClarpModule::Notifications));
    assert!(!module_enabled(&settings, None, ClarpModule::Organization));

    assert!(prefs::set_text(&mut settings, "modulespreset", "bogus").is_err());

    let exported = prefs::export(&settings);
    let mut restored = Settings::in_memory();
    let (applied, problems) = prefs::import(&mut restored, &exported);
    assert!(problems.is_empty(), "{problems:?}");
    assert_eq!(applied, 1);
    assert_eq!(client_preset(&restored), ModulePreset::Minimal);

    // prefs re-export matches modules::module_enabled.
    assert_eq!(
        prefs::module_enabled(&restored, None, ClarpModule::Updates),
        modules::module_enabled(&restored, None, ClarpModule::Updates)
    );
}

#[test]
fn server_info_parses_module_manifest_from_capabilities_and_contract() {
    let from_caps = json!({
        "capabilities": { "version": 1, "features": ["live_items", MODULE_MANIFEST_FEATURE] },
        "modules": ["Chats", "settings", "core", "updates", "notifications", "car_mode", "meeting"]
    });
    let manifest = HostModuleManifest::from_server_info(from_caps.as_object().unwrap());
    assert!(manifest.has_module_manifest);
    assert!(manifest.enforces_manifest());
    assert!(manifest.supports(ClarpModule::Updates));
    assert!(manifest.supports(ClarpModule::Notifications));
    assert!(manifest.supports(ClarpModule::CarMode));
    assert!(manifest.supports(ClarpModule::Meetings));
    assert!(!manifest.supports(ClarpModule::Teams));
    assert!(!manifest.supports(ClarpModule::Dashboards));
    assert!(!manifest.supports(ClarpModule::Intentions));
    assert!(!manifest.supports(ClarpModule::Stories));
    // Organization talks to a standalone pod-org-host, so a personal Host's
    // module manifest never hides it when enabled locally.
    assert!(modules::host_supports(Some(&manifest), ClarpModule::Organization));
    assert!(modules::any_host_supports(&[&manifest], ClarpModule::Organization));

    let from_contract = json!({
        "capabilities": { "version": 1, "features": [] },
        "contract": { "host": 240, "features": { "module_manifest": 240 } },
        "modules": ["chats", "settings", "core", "teams"]
    });
    let contract_manifest =
        HostModuleManifest::from_server_info(from_contract.as_object().unwrap());
    assert!(contract_manifest.has_module_manifest);
    assert!(contract_manifest.enforces_manifest());
    assert!(contract_manifest.supports(ClarpModule::Teams));
    assert!(!contract_manifest.supports(ClarpModule::Updates));

    let from_contract_bool = json!({
        "contract": { "features": { "module_manifest": true } },
        "modules": ["chats"]
    });
    let bool_manifest =
        HostModuleManifest::from_server_info(from_contract_bool.as_object().unwrap());
    assert!(bool_manifest.enforces_manifest());
    assert!(bool_manifest.supports(ClarpModule::Chats));
    assert!(
        bool_manifest.supports(ClarpModule::Settings),
        "core stays enabled even if omitted"
    );
    assert!(
        bool_manifest.supports(ClarpModule::Core),
        "core stays enabled even if omitted"
    );
    assert!(!bool_manifest.supports(ClarpModule::Teams));
}

#[test]
fn legacy_hosts_without_complete_module_manifest_fall_back_to_client_settings() {
    let settings = Settings::in_memory();

    // 1. Neither module_manifest nor modules present.
    let legacy = HostModuleManifest::from_server_info(
        json!({"capabilities": {"features": ["live_items"]}})
            .as_object()
            .unwrap(),
    );
    assert!(!legacy.has_module_manifest);
    assert!(legacy.modules.is_none());
    assert!(!legacy.enforces_manifest());
    assert!(module_enabled(&settings, Some(&legacy), ClarpModule::Teams));
    assert!(module_enabled(
        &settings,
        Some(&legacy),
        ClarpModule::Updates
    ));

    // 2. Top-level modules present WITHOUT module_manifest advertised -> must NOT restrict.
    let unadvertised = HostModuleManifest::from_server_info(
        json!({
            "capabilities": { "features": ["live_items"] },
            "modules": ["chats"]
        })
        .as_object()
        .unwrap(),
    );
    assert!(!unadvertised.has_module_manifest);
    assert_eq!(
        unadvertised.modules.as_deref(),
        Some(&["chats".to_owned()][..])
    );
    assert!(!unadvertised.enforces_manifest());
    assert!(host_supports(Some(&unadvertised), ClarpModule::Teams));
    assert!(module_enabled(
        &settings,
        Some(&unadvertised),
        ClarpModule::Teams
    ));

    // 3. module_manifest advertised WITHOUT top-level modules -> must NOT restrict.
    let missing_modules = HostModuleManifest::from_server_info(
        json!({
            "capabilities": { "features": ["module_manifest"] }
        })
        .as_object()
        .unwrap(),
    );
    assert!(missing_modules.has_module_manifest);
    assert!(missing_modules.modules.is_none());
    assert!(!missing_modules.enforces_manifest());
    assert!(module_enabled(
        &settings,
        Some(&missing_modules),
        ClarpModule::Teams
    ));

    // 4. contract.features.module_manifest == 0 or false -> treated as unadvertised.
    let zero_contract = HostModuleManifest::from_server_info(
        json!({
            "contract": { "features": { "module_manifest": 0 } },
            "modules": ["chats"]
        })
        .as_object()
        .unwrap(),
    );
    assert!(!zero_contract.enforces_manifest());
    assert!(module_enabled(
        &settings,
        Some(&zero_contract),
        ClarpModule::Teams
    ));
}

#[test]
fn client_and_host_intersection_and_multi_host_resolution() {
    let mut settings = Settings::in_memory();
    let baseline_host = HostModuleManifest::from_server_info(
        json!({
            "capabilities": { "features": ["module_manifest"] },
            "modules": ["chats", "settings", "core", "updates", "notifications"]
        })
        .as_object()
        .unwrap(),
    );
    let full_host = HostModuleManifest::from_server_info(
        json!({
            "capabilities": { "features": ["module_manifest"] },
            "modules": ["chats", "settings", "core", "updates", "notifications", "teams", "stories", "voice"]
        })
        .as_object()
        .unwrap(),
    );

    // Client full ∩ Host baseline -> baseline only.
    assert!(module_enabled(
        &settings,
        Some(&baseline_host),
        ClarpModule::Updates
    ));
    assert!(!module_enabled(
        &settings,
        Some(&baseline_host),
        ClarpModule::Teams
    ));
    assert!(!module_enabled(
        &settings,
        Some(&baseline_host),
        ClarpModule::Stories
    ));

    // Multi-host: at least one Host supporting teams enables it for a full client.
    assert!(any_host_supports(
        &[&baseline_host, &full_host],
        ClarpModule::Teams
    ));
    assert!(module_enabled_any_host(
        &settings,
        &[&baseline_host, &full_host],
        ClarpModule::Teams
    ));
    assert!(!module_enabled_any_host(
        &settings,
        &[&baseline_host, &baseline_host],
        ClarpModule::Teams
    ));
    assert!(module_enabled_any_host(&settings, &[], ClarpModule::Teams));

    // Client standard ∩ Host full -> standard only (client wins when narrower).
    prefs::set_text(&mut settings, "modulespreset", "standard").unwrap();
    assert!(module_enabled(
        &settings,
        Some(&full_host),
        ClarpModule::Updates
    ));
    assert!(!module_enabled(
        &settings,
        Some(&full_host),
        ClarpModule::Teams
    ));
    assert!(!module_enabled_any_host(
        &settings,
        &[&full_host],
        ClarpModule::Teams
    ));

    // Explicit modules/enabled override keeps core always enabled.
    settings.set(ENABLED_KEY, json!(["teams", "voice"]));
    let enabled = client_enabled_modules(&settings);
    assert!(enabled.contains(&ClarpModule::Chats));
    assert!(enabled.contains(&ClarpModule::Settings));
    assert!(enabled.contains(&ClarpModule::Core));
    assert!(enabled.contains(&ClarpModule::Teams));
    assert!(enabled.contains(&ClarpModule::Voice));
    assert!(!enabled.contains(&ClarpModule::Updates));
    assert!(module_enabled(
        &settings,
        Some(&full_host),
        ClarpModule::Teams
    ));
    assert!(!module_enabled(
        &settings,
        Some(&baseline_host),
        ClarpModule::Teams
    ));
}

#[test]
fn artifact_feed_and_transcription_helpers_follow_enabled_consumers() {
    let mut settings = Settings::in_memory();
    let minimal_host = HostModuleManifest::from_server_info(
        json!({
            "capabilities": { "features": ["module_manifest"] },
            "modules": ["chats", "settings", "core"]
        })
        .as_object()
        .unwrap(),
    );
    let baseline_host = HostModuleManifest::from_server_info(
        json!({
            "capabilities": { "features": ["module_manifest"] },
            "modules": ["chats", "settings", "core", "updates", "notifications"]
        })
        .as_object()
        .unwrap(),
    );
    let meetings_host = HostModuleManifest::from_server_info(
        json!({
            "capabilities": { "features": ["module_manifest"] },
            "modules": ["chats", "settings", "core", "meetings"]
        })
        .as_object()
        .unwrap(),
    );

    assert!(needs_artifacts_and_attention_feed(&settings, None));
    assert!(needs_artifacts_and_attention_feed(
        &settings,
        Some(&baseline_host)
    ));
    assert!(!needs_artifacts_and_attention_feed(
        &settings,
        Some(&minimal_host)
    ));
    assert!(needs_artifacts_and_attention_feed_any_host(
        &settings,
        &[&minimal_host, &baseline_host]
    ));
    assert!(!needs_artifacts_and_attention_feed_any_host(
        &settings,
        &[&minimal_host]
    ));

    assert!(needs_transcription_capabilities(&settings, None));
    assert!(!needs_transcription_capabilities(
        &settings,
        Some(&baseline_host)
    ));
    assert!(needs_transcription_capabilities(
        &settings,
        Some(&meetings_host)
    ));

    prefs::set_text(&mut settings, "modulespreset", "standard").unwrap();
    assert!(needs_artifacts_and_attention_feed(&settings, None));
    assert!(!needs_transcription_capabilities(&settings, None));

    prefs::set_text(&mut settings, "modulespreset", "minimal").unwrap();
    assert!(!needs_artifacts_and_attention_feed(&settings, None));
    assert!(!needs_transcription_capabilities(&settings, None));
}
