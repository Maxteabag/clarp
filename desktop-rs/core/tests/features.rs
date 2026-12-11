use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clarp_core::features::{
    DesktopFeatureRegistry, FeatureDataRequirement, FeatureDescriptor, FeatureRegistrar,
    FeatureTeardown, NavPlacement, PodDesktopFeature, catalog,
};
use clarp_core::modules::{ClarpModule, HostModuleManifest, ModulePreset};
use clarp_core::prefs;
use clarp_core::settings::Settings;
use serde_json::json;

#[test]
fn catalog_covers_all_canonical_modules_with_unique_nav_ids() {
    let items = catalog();
    assert_eq!(items.len(), ClarpModule::ALL.len());

    let mut seen_modules = HashSet::new();
    let mut seen_nav_ids = HashSet::new();
    for feat in &items {
        let id = feat.id();
        assert!(seen_modules.insert(id), "duplicate feature for {id:?}");
        let desc = feat.descriptor();
        assert_eq!(desc.id, id);
        assert_eq!(desc.is_core, id.is_core());
        for nav in desc.all_nav_items() {
            assert!(
                seen_nav_ids.insert(nav.id),
                "duplicate nav item id {}",
                nav.id
            );
            assert_eq!(nav.feature, id);
        }
    }
    for &module in ClarpModule::ALL {
        assert!(seen_modules.contains(&module), "missing catalog entry for {module:?}");
    }
}

#[test]
fn full_preset_activates_all_nav_items_commands_and_settings_sections() {
    let mut registry = DesktopFeatureRegistry::from_catalog();
    let settings = Settings::in_memory(); // defaults to Full preset
    let delta = registry.reconcile_for_settings(&settings, None, &[]);
    assert!(delta.changed());
    assert_eq!(registry.active_count(), ClarpModule::ALL.len());

    let primary_ids: Vec<&str> = registry
        .active_nav_items_for(NavPlacement::Primary)
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(
        primary_ids,
        vec![
            "nav.chats",
            "nav.search",
            "nav.artifacts",
            "nav.updates",
            "nav.intentions",
            "nav.dashboards",
            "nav.teams",
            "nav.organization",
        ]
    );

    let footer_ids: Vec<&str> = registry
        .active_nav_items_for(NavPlacement::Footer)
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(
        footer_ids,
        vec!["nav.voice", "nav.interaction-mode", "nav.settings"]
    );

    let sidebar_footer: Vec<(&str, &str)> = registry
        .active_sidebar_footer_items()
        .into_iter()
        .map(|item| (item.id, item.sidebar_accessible_id))
        .collect();
    assert_eq!(
        sidebar_footer,
        vec![
            ("nav.updates", "sidebar-updates"),
            ("nav.settings", "sidebar-settings"),
        ]
    );

    let workspace_menu: Vec<(&str, &str)> = registry
        .active_workspace_menu_items()
        .into_iter()
        .map(|item| (item.id, item.sidebar_accessible_id))
        .collect();
    assert_eq!(
        workspace_menu,
        vec![
            ("nav.artifacts", "workspace-menu-artifacts"),
            ("nav.intentions", "workspace-menu-intentions"),
            ("nav.dashboards", "workspace-menu-dashboards"),
            ("nav.organization", "workspace-menu-organization"),
            ("nav.teams", "workspace-menu-teams"),
        ]
    );

    for cmd in [
        "chats",
        "artifacts-library",
        "settings",
        "updates",
        "next-attention",
        "teams",
        "intentions",
        "dashboards",
        "organization",
        "talk",
        "mute",
        "split-right",
    ] {
        assert!(registry.is_command_allowed(cmd), "command {cmd} should be allowed in full preset");
    }
    assert!(registry.inactive_command_ids().is_empty());
    assert!(registry.is_settings_section_allowed("VOICE & AUDIO"));
    assert!(registry.is_settings_section_allowed("NOTIFICATIONS"));
    assert!(registry.has_data_requirement(FeatureDataRequirement::ArtifactsFeed));
    assert!(registry.has_data_requirement(FeatureDataRequirement::TranscriptionCapabilities));
    assert!(registry.has_data_requirement(FeatureDataRequirement::VoicePlayback));
    assert!(registry.active_sse_event_kinds().contains("intention-updated"));
    assert!(registry.active_sse_event_kinds().contains("audio"));
    assert!(registry.is_sse_event_allowed("audio"));
    assert!(registry.is_sse_event_allowed("intention-updated"));
    assert!(registry.is_sse_event_allowed("dashboard-updated"));
    assert!(registry.is_sse_event_allowed("future-additive-event"));
    assert!(registry.active_artifact_kinds().contains("dashboard"));
}

#[test]
fn standard_preset_activates_baseline_features_only() {
    let mut registry = DesktopFeatureRegistry::from_catalog();
    let mut settings = Settings::in_memory();
    prefs::set_text(&mut settings, "modulespreset", "standard").unwrap();

    registry.reconcile_for_settings(&settings, None, &[]);
    assert_eq!(registry.active_count(), ModulePreset::Standard.modules().len());

    let primary_ids: Vec<&str> = registry
        .active_nav_items_for(NavPlacement::Primary)
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(
        primary_ids,
        vec![
            "nav.chats",
            "nav.search",
            "nav.artifacts",
            "nav.updates",
            "nav.organization",
        ]
    );

    let footer_ids: Vec<&str> = registry
        .active_nav_items_for(NavPlacement::Footer)
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(footer_ids, vec!["nav.interaction-mode", "nav.settings"]);

    let sidebar_ids: Vec<&str> = registry
        .active_sidebar_footer_items()
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(sidebar_ids, vec!["nav.updates", "nav.settings"]);

    let workspace_ids: Vec<&str> = registry
        .active_workspace_menu_items()
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(workspace_ids, vec!["nav.artifacts", "nav.organization"]);

    for allowed in ["chats", "artifacts-library", "settings", "updates", "next-attention", "organization"] {
        assert!(registry.is_command_allowed(allowed), "{allowed} should be allowed in standard");
    }
    for blocked in ["teams", "intentions", "dashboards", "talk", "mute"] {
        assert!(!registry.is_command_allowed(blocked), "{blocked} should be blocked in standard");
        assert!(registry.inactive_command_ids().contains(blocked));
    }

    assert!(registry.is_settings_section_allowed("NOTIFICATIONS"));
    assert!(!registry.is_settings_section_allowed("VOICE & AUDIO"));
    assert!(registry.has_data_requirement(FeatureDataRequirement::ArtifactsFeed));
    assert!(!registry.has_data_requirement(FeatureDataRequirement::TranscriptionCapabilities));
    assert!(!registry.has_data_requirement(FeatureDataRequirement::VoicePlayback));
}

#[test]
fn minimal_preset_keeps_only_core_and_cannot_disable_core_modules() {
    let mut registry = DesktopFeatureRegistry::from_catalog();
    let mut settings = Settings::in_memory();
    prefs::set_text(&mut settings, "modulespreset", "minimal").unwrap();

    registry.reconcile_for_settings(&settings, None, &[]);
    assert_eq!(registry.active_count(), ClarpModule::CORE.len());

    // Passing an empty set must still retain all always-on core modules.
    let delta = registry.reconcile(&HashSet::new());
    assert!(!delta.changed(), "empty reconcile after minimal must be a strict no-op");
    for &core in ClarpModule::CORE {
        assert!(registry.is_feature_active(core), "core module {core:?} must stay active");
    }

    let primary_ids: Vec<&str> = registry
        .active_nav_items_for(NavPlacement::Primary)
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(primary_ids, vec!["nav.chats", "nav.search", "nav.artifacts"]);

    let footer_ids: Vec<&str> = registry
        .active_nav_items_for(NavPlacement::Footer)
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(footer_ids, vec!["nav.interaction-mode", "nav.settings"]);

    let sidebar_ids: Vec<&str> = registry
        .active_sidebar_footer_items()
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(sidebar_ids, vec!["nav.settings"]);

    let workspace_ids: Vec<&str> = registry
        .active_workspace_menu_items()
        .into_iter()
        .map(|item| item.id)
        .collect();
    assert_eq!(workspace_ids, vec!["nav.artifacts"]);

    assert_eq!(registry.fallback_surface("chats"), None);
    assert_eq!(registry.fallback_surface("artifacts"), None);
    assert_eq!(registry.fallback_surface("settings"), None);
    assert_eq!(registry.fallback_surface("updates"), Some("chats"));
    assert_eq!(registry.fallback_surface("teams"), Some("chats"));
    assert_eq!(registry.fallback_surface("intentions"), Some("chats"));
    assert_eq!(registry.fallback_surface("dashboards"), Some("chats"));
    assert_eq!(registry.fallback_surface("organization"), Some("chats"));

    assert!(!registry.has_data_requirement(FeatureDataRequirement::ArtifactsFeed));
    assert!(!registry.is_settings_section_allowed("NOTIFICATIONS"));
    assert!(!registry.is_settings_section_allowed("VOICE & AUDIO"));
    assert!(!registry.is_sse_event_allowed("audio"));
    assert!(!registry.is_sse_event_allowed("tts-error"));
    assert!(!registry.is_sse_event_allowed("artifact-updated"));
    assert!(!registry.is_sse_event_allowed("attention-updated"));
    assert!(!registry.is_sse_event_allowed("notification-settings-changed"));
    assert!(!registry.is_sse_event_allowed("intention-updated"));
    assert!(!registry.is_sse_event_allowed("dashboard-updated"));
    assert!(!registry.is_sse_event_allowed("story-updated"));
    assert!(registry.is_sse_event_allowed("background-job-updated"));
    assert!(registry.is_sse_event_allowed("agent-state"));
    assert!(registry.is_sse_event_allowed("future-additive-event"));
}

#[test]
fn dynamic_reconciliation_when_host_disables_modules_and_multi_host_union() {
    let mut registry = DesktopFeatureRegistry::from_catalog();
    let settings = Settings::in_memory(); // Full client preset

    // 1. Start on legacy host -> full catalog active.
    registry.reconcile_for_settings(&settings, None, &[]);
    assert!(registry.is_feature_active(ClarpModule::Teams));
    assert!(registry.is_feature_active(ClarpModule::Intentions));
    assert!(registry.is_feature_active(ClarpModule::Voice));

    // 2. Host manifest restricts to baseline (updates + notifications only).
    let restricted_host = HostModuleManifest::from_server_info(
        json!({
            "capabilities": { "features": ["module_manifest"] },
            "modules": ["chats", "settings", "core", "updates", "notifications"]
        })
        .as_object()
        .unwrap(),
    );
    let delta = registry.reconcile_for_settings(&settings, Some(&restricted_host), &[&restricted_host]);
    assert!(delta.changed());
    assert!(delta.disabled.contains(&ClarpModule::Teams));
    assert!(delta.disabled.contains(&ClarpModule::Intentions));
    assert!(delta.disabled.contains(&ClarpModule::Dashboards));
    assert!(delta.disabled.contains(&ClarpModule::Voice));
    assert!(registry.is_feature_active(ClarpModule::Updates));
    assert!(registry.is_feature_active(ClarpModule::Notifications));
    // Organization talks to standalone pod-org-host and is never gated by personal Host manifest.
    assert!(registry.is_feature_active(ClarpModule::Organization));
    assert!(!registry.is_surface_active("teams"));
    assert_eq!(registry.fallback_surface("teams"), Some("chats"));
    assert!(!registry.is_command_allowed("talk"));
    assert!(!registry.is_command_allowed("intentions"));
    assert!(!registry.active_sse_event_kinds().contains("team-message"));

    // 3. Reconciling again with the same host is a strict no-op.
    let noop = registry.reconcile_for_settings(&settings, Some(&restricted_host), &[&restricted_host]);
    assert!(!noop.changed());

    // 4. Multi-host: primary host omits updates, peer host supports updates -> Updates remains active.
    let minimal_host = HostModuleManifest::from_server_info(
        json!({
            "capabilities": { "features": ["module_manifest"] },
            "modules": ["chats", "settings", "core"]
        })
        .as_object()
        .unwrap(),
    );
    registry.reconcile_for_settings(
        &settings,
        Some(&minimal_host),
        &[&minimal_host, &restricted_host],
    );
    assert!(
        registry.is_feature_active(ClarpModule::Updates),
        "Updates is cross-host enabled when any connected Host supports it"
    );
    assert!(!registry.is_feature_active(ClarpModule::Notifications));
}

#[test]
fn teardown_runs_in_reverse_registration_order_without_leaks() {
    struct SpyTeardown {
        module: ClarpModule,
        log: Arc<Mutex<Vec<ClarpModule>>>,
    }
    impl FeatureTeardown for SpyTeardown {
        fn teardown(self: Box<Self>) {
            self.log.lock().unwrap().push(self.module);
        }
    }
    struct SpyFeature {
        id: ClarpModule,
        log: Arc<Mutex<Vec<ClarpModule>>>,
    }
    impl PodDesktopFeature for SpyFeature {
        fn id(&self) -> ClarpModule {
            self.id
        }
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor {
                id: self.id,
                is_core: self.id.is_core(),
                nav_item: None,
                extra_nav_items: Vec::new(),
                commands: Vec::new(),
                settings_section: None,
                sse_event_kinds: &[],
                artifact_kinds: &[],
                data_requirements: &[],
                cross_host_enabled: false,
            }
        }
        fn register(&self, reg: &mut FeatureRegistrar) -> Box<dyn FeatureTeardown> {
            reg.register_descriptor(&self.descriptor());
            Box::new(SpyTeardown {
                module: self.id,
                log: Arc::clone(&self.log),
            })
        }
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let features: Vec<Box<dyn PodDesktopFeature>> = vec![
        Box::new(SpyFeature { id: ClarpModule::Chats, log: Arc::clone(&log) }),
        Box::new(SpyFeature { id: ClarpModule::Settings, log: Arc::clone(&log) }),
        Box::new(SpyFeature { id: ClarpModule::Core, log: Arc::clone(&log) }),
        Box::new(SpyFeature { id: ClarpModule::Updates, log: Arc::clone(&log) }),
        Box::new(SpyFeature { id: ClarpModule::Teams, log: Arc::clone(&log) }),
    ];
    let mut reg = DesktopFeatureRegistry::new(features);
    assert_eq!(reg.active_count(), 3);

    // Enable Updates then Teams.
    let both: HashSet<ClarpModule> = [ClarpModule::Updates, ClarpModule::Teams].into_iter().collect();
    let d1 = reg.reconcile(&both);
    assert_eq!(d1.enabled, vec![ClarpModule::Updates, ClarpModule::Teams]);
    assert!(d1.disabled.is_empty());

    // Reconcile same set -> zero teardowns.
    let d2 = reg.reconcile(&both);
    assert!(!d2.changed());
    assert!(log.lock().unwrap().is_empty());

    // Disable both -> torn down in reverse registration order (Teams then Updates), core untouched.
    let d3 = reg.reconcile(&HashSet::new());
    assert_eq!(d3.disabled, vec![ClarpModule::Teams, ClarpModule::Updates]);
    assert_eq!(*log.lock().unwrap(), vec![ClarpModule::Teams, ClarpModule::Updates]);
    assert_eq!(reg.active_count(), 3);
}

fn collect_files(dir: &Path, ext: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, ext, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some(ext) {
            out.push(path);
        }
    }
}

/// Boundary gate (pod-feature-contract.md §7): verifies zero scattered
/// `module_enabled` calls in core Slint UI Rust files outside `composition.rs`
/// and settings, and zero hardcoded per-module visibility flags in `.slint` files.
#[test]
fn boundary_zero_scattered_module_enabled_in_core_ui() {
    let desktop_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let slint_src = desktop_root.join("slint-app/src");
    let slint_ui = desktop_root.join("slint-app/ui");

    let mut rs_files = Vec::new();
    collect_files(&slint_src, "rs", &mut rs_files);
    assert!(rs_files.len() > 20, "expected slint-app/src files");

    let mut violations = Vec::new();
    for path in &rs_files {
        let rel = path
            .strip_prefix(&desktop_root)
            .unwrap_or(path)
            .display()
            .to_string();
        // Allowed locations per pod-feature-contract.md §7:
        // single Boot Composition Root, settings toggle UI, and tests/e2e.
        if rel == "slint-app/src/composition.rs"
            || rel.starts_with("slint-app/src/e2e/")
            || rel == "slint-app/src/settings_view.rs"
            || rel == "slint-app/src/catalogue/settings.rs"
        {
            continue;
        }
        let source = fs::read_to_string(path).expect("read rust source");
        let prod = source.split("#[cfg(test)]").next().unwrap_or(&source);
        for (idx, line) in prod.lines().enumerate() {
            let code = line.split("//").next().unwrap_or(line);
            if code.contains("module_enabled") {
                violations.push(format!("{rel}:{}: {}", idx + 1, line.trim()));
            }
        }
    }

    let mut slint_files = Vec::new();
    collect_files(&slint_ui, "slint", &mut slint_files);
    assert!(slint_files.len() > 10, "expected slint-app/ui files");
    let banned_ui_tokens = [
        "show-updates",
        "show-intentions",
        "show-dashboards",
        "show-teams",
        "show-organization",
        "show-voice",
        "module-updates",
        "module-teams",
        "module-intentions",
        "module-dashboards",
        "module-organization",
        "module-voice",
    ];
    for path in &slint_files {
        let rel = path
            .strip_prefix(&desktop_root)
            .unwrap_or(path)
            .display()
            .to_string();
        let source = fs::read_to_string(path).expect("read slint source");
        for (idx, line) in source.lines().enumerate() {
            let code = line.split("//").next().unwrap_or(line);
            for token in banned_ui_tokens {
                if code.contains(token) {
                    violations.push(format!("{rel}:{}: forbidden '{token}' in {}", idx + 1, line.trim()));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Zero-if conformance violations found:\n{}",
        violations.join("\n")
    );
}

fn collect_desktop_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if matches!(name, "target" | "tests" | "e2e") {
                continue;
            }
            collect_desktop_sources(&path, out);
        } else if matches!(path.extension().and_then(|e| e.to_str()), Some("rs" | "slint")) {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if name == "tests.rs" || name.ends_with("_tests.rs") {
                continue;
            }
            out.push(path);
        }
    }
}

/// Boundary gate: every non-test, non-e2e `.rs` and `.slint` source file across
/// `desktop-rs/{core,net,engine,input,presenter,slint-app,component-lab}` must stay at
/// or below 850 lines to prevent monolithic re-accumulation.
#[test]
fn no_desktop_source_file_exceeds_850_lines() {
    const MAX_LINES: usize = 850;
    let desktop_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let crates = ["core", "net", "engine", "input", "presenter", "slint-app", "component-lab"];

    let mut files = Vec::new();
    for crate_dir in crates {
        collect_desktop_sources(&desktop_root.join(crate_dir), &mut files);
    }
    files.sort();
    assert!(files.len() > 80, "expected desktop-rs source files, found {}", files.len());

    let mut oversized = Vec::new();
    for path in &files {
        let source = fs::read_to_string(path).expect("read desktop source");
        let lines = source.lines().count();
        if lines > MAX_LINES {
            let rel = path
                .strip_prefix(&desktop_root)
                .unwrap_or(path)
                .display()
                .to_string();
            oversized.push(format!("{rel}: {lines} lines (limit {MAX_LINES})"));
        }
    }

    assert!(
        oversized.is_empty(),
        "Desktop source files exceeding {MAX_LINES} lines:\n{}",
        oversized.join("\n")
    );
}

/// Boundary gate: `clarp-presenter` (`desktop-rs/presenter`) MUST remain a
/// pure-Rust, toolkit-free headless layer — it may NEVER depend on `slint`,
/// `slint-build`, `clarp-slint`, or any GUI/windowing/async-runtime crate.
#[test]
fn boundary_presenter_has_zero_slint_or_gui_dependencies() {
    let desktop_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let workspace_toml = fs::read_to_string(desktop_root.join("Cargo.toml"))
        .expect("read desktop-rs/Cargo.toml");
    assert!(
        workspace_toml.contains("\"presenter\""),
        "desktop-rs/Cargo.toml must register \"presenter\" as a workspace member"
    );

    let presenter_toml = fs::read_to_string(desktop_root.join("presenter/Cargo.toml"))
        .expect("read desktop-rs/presenter/Cargo.toml");
    let forbidden_deps = [
        "slint",
        "slint-build",
        "clarp-slint",
        "i-slint-core",
        "i-slint-backend-testing",
        "wry",
        "gtk",
        "rfd",
        "rodio",
        "arboard",
        "ksni",
        "raw-window-handle",
        "tokio",
    ];
    let mut violations = Vec::new();
    for (idx, line) in presenter_toml.lines().enumerate() {
        let code = line.split('#').next().unwrap_or(line).trim();
        let Some((lhs, _)) = code.split_once('=') else {
            continue;
        };
        let dep_name = lhs.trim().trim_matches('"');
        if forbidden_deps.contains(&dep_name) {
            violations.push(format!(
                "presenter/Cargo.toml:{}: forbidden dependency `{dep_name}`",
                idx + 1
            ));
        }
    }
    assert!(
        presenter_toml.contains("clarp-core") && presenter_toml.contains("clarp-engine"),
        "presenter/Cargo.toml must depend on clarp-core and clarp-engine"
    );

    let mut rs_files = Vec::new();
    collect_files(&desktop_root.join("presenter/src"), "rs", &mut rs_files);
    assert!(
        rs_files.len() >= 10,
        "expected >= 10 presenter/src Rust files, found {}",
        rs_files.len()
    );
    for path in &rs_files {
        let rel = path
            .strip_prefix(&desktop_root)
            .unwrap_or(path)
            .display()
            .to_string();
        let source = fs::read_to_string(path).expect("read presenter source");
        for (idx, line) in source.lines().enumerate() {
            let code = line.split("//").next().unwrap_or(line);
            for banned in ["slint::", "use slint", "slint_build", "clarp_slint", "tokio::", "use tokio"] {
                if code.contains(banned) {
                    violations.push(format!(
                        "{rel}:{}: forbidden token `{banned}` in {}",
                        idx + 1,
                        line.trim()
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "clarp-presenter toolkit-isolation violations:\n{}",
        violations.join("\n")
    );
}

/// Boundary gate: `clarp-input` (`desktop-rs/input`) MUST remain a pure-Rust,
/// zero-Slint, zero-GUI, zero-Tokio, zero-Engine crate so modal Vim state and
/// keymap resolution compile and test headlessly in milliseconds.
#[test]
fn boundary_input_has_zero_slint_or_gui_or_engine_dependencies() {
    let desktop_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let workspace_toml = fs::read_to_string(desktop_root.join("Cargo.toml"))
        .expect("read desktop-rs/Cargo.toml");
    assert!(
        workspace_toml.contains("\"input\""),
        "desktop-rs/Cargo.toml must register \"input\" as a workspace member"
    );

    let input_toml = fs::read_to_string(desktop_root.join("input/Cargo.toml"))
        .expect("read desktop-rs/input/Cargo.toml");
    let forbidden_deps = [
        "slint",
        "slint-build",
        "clarp-slint",
        "clarp-engine",
        "clarp-net",
        "clarp-presenter",
        "i-slint-core",
        "i-slint-backend-testing",
        "wry",
        "gtk",
        "rfd",
        "rodio",
        "arboard",
        "ksni",
        "raw-window-handle",
        "tokio",
    ];
    let mut violations = Vec::new();
    for (idx, line) in input_toml.lines().enumerate() {
        let code = line.split('#').next().unwrap_or(line).trim();
        let Some((lhs, _)) = code.split_once('=') else {
            continue;
        };
        let dep_name = lhs.trim().trim_matches('"');
        if forbidden_deps.contains(&dep_name) {
            violations.push(format!(
                "input/Cargo.toml:{}: forbidden dependency `{dep_name}`",
                idx + 1
            ));
        }
    }
    assert!(
        input_toml.contains("clarp-core"),
        "input/Cargo.toml must depend on clarp-core"
    );

    let mut rs_files = Vec::new();
    collect_files(&desktop_root.join("input/src"), "rs", &mut rs_files);
    assert!(
        rs_files.len() >= 5,
        "expected >= 5 input/src Rust files, found {}",
        rs_files.len()
    );
    for path in &rs_files {
        let rel = path
            .strip_prefix(&desktop_root)
            .unwrap_or(path)
            .display()
            .to_string();
        let source = fs::read_to_string(path).expect("read input source");
        for (idx, line) in source.lines().enumerate() {
            let code = line.split("//").next().unwrap_or(line);
            for banned in [
                "slint::",
                "use slint",
                "slint_build",
                "clarp_slint",
                "clarp_engine",
                "clarp_net",
                "clarp_presenter",
                "tokio::",
                "use tokio",
            ] {
                if code.contains(banned) {
                    violations.push(format!(
                        "{rel}:{}: forbidden token `{banned}` in {}",
                        idx + 1,
                        line.trim()
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "clarp-input toolkit/engine-isolation violations:\n{}",
        violations.join("\n")
    );
}

fn extract_quoted_arms(block: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in block.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("Self::") else { continue };
        let Some((variant, rhs)) = rest.split_once("=>") else { continue };
        let Some((_, after_q)) = rhs.split_once('"') else { continue };
        let Some((wire, _)) = after_q.split_once('"') else { continue };
        out.push((variant.trim().to_string(), wire.to_string()));
    }
    out
}

fn extract_self_variants(block: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = block;
    while let Some(idx) = rest.find("Self::") {
        let after = &rest[idx + 6..];
        let end = after
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .unwrap_or(after.len());
        if end > 0 {
            out.push(after[..end].to_string());
        }
        rest = &after[end..];
    }
    out
}

/// Cross-layer contract parity test: asserts that `desktop-rs/core`'s canonical
/// `ClarpModule` wire strings and `ModulePreset` definitions stay in lockstep
/// with `server-rs/crates/clarp-protocol/src/modules.rs` (when present in the
/// monorepo checkout) so Host and Desktop never drift on wire names or presets.
#[test]
fn host_protocol_modules_and_presets_match_desktop_core() {
    let proto_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../server-rs/crates/clarp-protocol/src/modules.rs");
    if !proto_path.exists() {
        // Standalone desktop-rs syncs (e.g. buildbox-cargo desktop-rs) omit server-rs/.
        return;
    }
    let src = fs::read_to_string(&proto_path).expect("read server-rs clarp-protocol modules.rs");

    // 1. MODULE_MANIFEST_FEATURE constant matches verbatim.
    let expected_feature = format!(
        "pub const MODULE_MANIFEST_FEATURE: &str = \"{}\";",
        clarp_core::modules::MODULE_MANIFEST_FEATURE
    );
    assert!(
        src.contains(&expected_feature),
        "Host protocol MODULE_MANIFEST_FEATURE does not match desktop core ({expected_feature})"
    );

    // 2. Host Module::key(self) wire strings match all Host-backed ClarpModule::host_key() entries.
    let key_start = src
        .find("pub const fn key(self)")
        .expect("locate Module::key in clarp-protocol");
    let key_end = src[key_start..]
        .find("pub const fn is_core(self)")
        .expect("locate end of Module::key");
    let host_key_arms = extract_quoted_arms(&src[key_start..key_start + key_end]);
    assert!(
        host_key_arms.len() >= 15,
        "expected >= 15 Host Module::key arms, parsed {}",
        host_key_arms.len()
    );
    let variant_to_key: std::collections::HashMap<String, String> =
        host_key_arms.iter().cloned().collect();
    let host_wire_keys: HashSet<String> = host_key_arms.iter().map(|(_, k)| k.clone()).collect();

    // Organization talks to standalone pod-org-host rather than the personal Host manifest.
    let desktop_host_keys: HashSet<String> = ClarpModule::ALL
        .iter()
        .copied()
        .filter(|m| *m != ClarpModule::Organization)
        .map(|m| m.host_key().to_string())
        .collect();
    assert_eq!(
        desktop_host_keys, host_wire_keys,
        "desktop ClarpModule::host_key() set drifted from server-rs clarp-protocol Module::key()"
    );
    for wire in &host_wire_keys {
        let parsed = ClarpModule::parse(wire)
            .unwrap_or_else(|| panic!("desktop ClarpModule::parse failed on Host wire key `{wire}`"));
        assert_eq!(parsed.host_key(), wire.as_str());
    }

    // 3. Host Module::CORE matches desktop ClarpModule::CORE.
    let core_decl = src
        .find("pub const CORE:")
        .expect("locate Module::CORE in clarp-protocol");
    let core_eq = core_decl
        + src[core_decl..]
            .find('=')
            .expect("locate '=' in Module::CORE");
    let core_end = core_eq
        + src[core_eq..]
            .find(';')
            .expect("locate ';' ending Module::CORE");
    let host_core_keys: HashSet<String> = extract_self_variants(&src[core_eq..core_end])
        .into_iter()
        .map(|v| variant_to_key[&v].clone())
        .collect();
    let desktop_core_keys: HashSet<String> = ClarpModule::CORE
        .iter()
        .map(|m| m.host_key().to_string())
        .collect();
    assert_eq!(
        desktop_core_keys, host_core_keys,
        "desktop ClarpModule::CORE drifted from Host Module::CORE"
    );

    // 4. Host Module::STANDARD matches desktop ClarpModule::STANDARD (excluding standalone Organization).
    let std_decl = src
        .find("pub const STANDARD:")
        .expect("locate Module::STANDARD in clarp-protocol");
    let std_eq = std_decl
        + src[std_decl..]
            .find('=')
            .expect("locate '=' in Module::STANDARD");
    let std_end = std_eq
        + src[std_eq..]
            .find(';')
            .expect("locate ';' ending Module::STANDARD");
    let host_std_keys: HashSet<String> = extract_self_variants(&src[std_eq..std_end])
        .into_iter()
        .map(|v| variant_to_key[&v].clone())
        .collect();
    let desktop_std_keys: HashSet<String> = ClarpModule::STANDARD
        .iter()
        .copied()
        .filter(|m| *m != ClarpModule::Organization)
        .map(|m| m.host_key().to_string())
        .collect();
    assert_eq!(
        desktop_std_keys, host_std_keys,
        "desktop ClarpModule::STANDARD (Host-backed) drifted from Host Module::STANDARD"
    );

    // 5. Host ModulePreset::as_str wire strings match desktop ModulePreset::as_str.
    let preset_start = src
        .find("impl ModulePreset")
        .expect("locate impl ModulePreset in clarp-protocol");
    let preset_end = src[preset_start..]
        .find("pub fn parse(")
        .expect("locate end of ModulePreset::as_str");
    let host_presets: HashSet<String> = extract_quoted_arms(&src[preset_start..preset_start + preset_end])
        .into_iter()
        .map(|(_, s)| s)
        .collect();
    let desktop_presets: HashSet<String> = [
        ModulePreset::Minimal,
        ModulePreset::Standard,
        ModulePreset::Full,
    ]
    .into_iter()
    .map(|p| p.as_str().to_string())
    .collect();
    assert_eq!(
        desktop_presets, host_presets,
        "desktop ModulePreset wire strings drifted from Host ModulePreset"
    );
}

/// Automated open-source privacy boundary guard: scans `desktop-rs/` sources,
/// UI files, i18n catalogs, scripts, and docs to guarantee zero regressions of
/// personal hostnames, real tailnet domains, personal home paths, or employer
/// identifiers.
#[test]
fn no_personal_or_corp_identifiers_in_desktop_sources() {
    const SKIP_NAMES: &[&str] = &[
        ".git",
        "target",
        "node_modules",
        "dist",
        ".build",
        "vendor",
        "__pycache__",
    ];
    const SKIP_EXTS: &[&str] = &[
        "png", "jpg", "jpeg", "gif", "webp", "ico", "bmp", "svg", "woff", "woff2", "ttf", "otf",
        "mo", "pdf", "wav", "mp3", "ogg", "mp4", "webm", "zip", "gz", "tar", "db", "sqlite",
        "sqlite3", "body", "lock",
    ];
    // Constructed with concat! so this guard test itself never contains a literal forbidden token.
    const FORBIDDEN: &[&str] = &[
        concat!("elite", "book"),
        concat!("laptop", "studio"),
        concat!("ai-", "swarm"),
        concat!("ec", "it-", "buildbox"),
        concat!("tailf", "14237.ts.net"),
        concat!("/home/pe", "ter"),
        concat!("/media/pe", "ter"),
        concat!("/users/pe", "ter"),
        concat!("ec", "it ", "solutions"),
        concat!("ec", "it", "solutions"),
        concat!("bj", "ørn"),
        concat!("xp", "s15"),
        concat!("xp", "s-15"),
        concat!("xp", "s 15"),
        concat!("haz", "el-74f6"),
        concat!("arn", "ie-85ef"),
        concat!("max", "imus-6c37"),
        concat!("jas", "per-050b"),
        concat!("ne", "on-fixer"),
    ];

    fn collect_text_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if SKIP_NAMES.contains(&name_str.as_ref()) {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if ft.is_dir() {
                collect_text_files(&path, out);
            } else if ft.is_file() {
                let skip_ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| SKIP_EXTS.contains(&e.to_ascii_lowercase().as_str()));
                if !skip_ext {
                    out.push(path);
                }
            }
        }
    }

    let desktop_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    collect_text_files(&desktop_root, &mut files);
    files.sort();
    assert!(
        files.len() >= 100,
        "expected >= 100 desktop-rs files, found {}",
        files.len()
    );

    let mut violations = Vec::new();
    let mut files_checked = 0usize;
    for path in &files {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        files_checked += 1;
        let text = String::from_utf8_lossy(&bytes);
        let rel = path.strip_prefix(&desktop_root).unwrap_or(path).display();
        for (idx, line) in text.lines().enumerate() {
            let lower = line.to_lowercase();
            for &needle in FORBIDDEN {
                if lower.contains(needle) {
                    violations.push(format!("{rel}:{}: matched forbidden identifier", idx + 1));
                    break;
                }
            }
        }
    }

    assert!(
        files_checked >= 100,
        "expected >= 100 desktop-rs text files scanned, checked {files_checked}"
    );
    assert!(
        violations.is_empty(),
        "desktop privacy boundary violations found ({} hits across {files_checked} files):\n{}",
        violations.len(),
        violations.join("\n")
    );
}
