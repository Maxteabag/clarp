use std::sync::atomic::{AtomicUsize, Ordering};

use clarp_feature_sdk::FeatureBoundaryAudit;
use clarp_store_mem::MemKeyValue;
use serde_json::json;

use super::*;
use crate::modules::{ModulesConfig, Preset};

/// A Host's configuration over its own folder, with `modules`.
fn config_with(name: &str, modules: ModulesConfig) -> Config {
    let dir =
        std::env::temp_dir().join(format!("clarp-features-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let at = dir.to_str().unwrap();
    let args = ["--data", at, "--run", at, "--cwd", at, "--config", at].map(String::from);
    let mut config = Config::from_args(args.into_iter()).unwrap();
    config.modules = modules;
    config
}

fn without(keys: &[&str]) -> ModulesConfig {
    let mut modules = ModulesConfig::full();
    let keys: Vec<String> = keys.iter().map(|key| (*key).to_string()).collect();
    modules.apply_overrides(&[], &keys);
    modules
}

/// Composes `config`'s features over a key-value engine on disk, as the Host does.
fn compose(config: &Config) -> HostFeatureRegistry {
    let tables = clarp_store_sqlite::SqliteKeyValue::new();
    HostFeatureRegistry::compose(&FeatureBuild {
        config,
        tables: &tables,
    })
    .unwrap()
}

static BUILT: AtomicUsize = AtomicUsize::new(0);

struct Probe;

impl PodHostFeature for Probe {
    fn id(&self) -> &'static str {
        "teams"
    }
    fn capabilities(&self) -> &'static [&'static str] {
        &["teams"]
    }
}

fn build_probe(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    BUILT.fetch_add(1, Ordering::SeqCst);
    Ok(Arc::new(Probe))
}

const PROBE_CATALOG: &[FeatureEntry] = &[FeatureEntry {
    descriptor: FeatureDescriptor {
        module: Module::Teams,
        capabilities: &["teams"],
        event_kinds: &EventKinds::NONE,
        shared_parts: &[],
        admin_command: None,
        agent_tool: None,
    },
    shared: &[],
    build: build_probe,
}];

/// Every optional module in `Module::ALL` (every module outside `Module::STANDARD`).
const OPTIONAL: [Module; 14] = [
    Module::Calls,
    Module::CarMode,
    Module::Dashboards,
    Module::Flic,
    Module::Goals,
    Module::Intentions,
    Module::Janitors,
    Module::Meetings,
    Module::Oracle,
    Module::Podcasts,
    Module::Stories,
    Module::Teams,
    Module::Voice,
    Module::Watch,
];

#[test]
fn every_catalog_entry_builds_the_feature_it_describes() {
    FeatureBoundaryAudit::audit_catalog(&CATALOG_DESCRIPTORS).unwrap();
    let config = config_with("catalog", ModulesConfig::full());
    let tables = MemKeyValue::new();
    let build = FeatureBuild {
        config: &config,
        tables: &tables,
    };
    for entry in CATALOG {
        let feature = (entry.build)(&build).unwrap();
        assert_eq!(feature.id(), entry.descriptor.id());
        assert_eq!(feature.is_core(), entry.descriptor.is_core());
        assert_eq!(feature.capabilities(), entry.descriptor.capabilities);
        assert_eq!(feature.event_kinds(), entry.descriptor.event_kinds);
        assert_eq!(feature.admin_command(), entry.descriptor.admin_command);
        assert_eq!(feature.agent_tool(), entry.descriptor.agent_tool);
        let shared_keys: Vec<&str> = entry.shared.iter().map(|part| part.key()).collect();
        assert_eq!(
            shared_keys.as_slice(),
            entry.descriptor.shared_parts,
            "shared parts mismatch for {}",
            entry.descriptor.id()
        );
    }
    let mut modules: Vec<Module> = CATALOG.iter().map(|entry| entry.descriptor.module).collect();
    modules.sort();
    assert_eq!(modules, OPTIONAL, "one catalog entry per optional module");
    let expected_optional: Vec<Module> = Module::ALL
        .into_iter()
        .filter(|m| !Module::STANDARD.contains(m))
        .collect();
    assert_eq!(
        modules, expected_optional,
        "every non-baseline module in Module::ALL must be in features::CATALOG"
    );
}

#[test]
fn full_profile_registers_every_optional_feature_and_publishes_the_same_manifest() {
    let config = config_with("full", ModulesConfig::full());
    let registry = compose(&config);
    for module in OPTIONAL {
        assert!(registry.has(module.key()), "{module:?}");
    }
    assert_eq!(registry.features().count(), OPTIONAL.len());
    assert_eq!(registry.manifest_entries().len(), OPTIONAL.len());
    assert!(registry.manifest_entries().iter().all(|entry| entry.enabled));
    assert_eq!(registry.manifest(), config.modules.manifest());
    assert!(registry.admin_command("intention").is_some());
    assert!(registry.admin_command("leader-decision").is_some());
    assert!(registry.agent_tool("pod-story").is_some());
    assert!(registry.agent_tool("clarp-story").is_some());
    assert!(registry.agent_tool("pod-admin").is_none());
    assert!(registry.agent_tool("clarp-admin").is_none());
    assert!(registry.service::<clarp_teams::Desk>().is_some());
    assert!(config.data_dir.join("teams.db").is_file());
    assert!(
        registry
            .service::<crate::calls::opening_launch::Gate>()
            .is_some()
    );
    assert!(registry.shares(speech::SPEECH_KEY));
    assert!(registry.shares(speech::GENERATION_KEY));
    for capability in teams::CAPABILITIES
        .iter()
        .chain(oracle::CAPABILITIES)
        .chain(janitors::CAPABILITIES)
    {
        assert!(registry.advertises(capability), "{capability}");
    }
}

#[test]
fn disabled_intentions_is_never_registered_and_leaves_the_manifest() {
    let config = config_with("no-intentions", without(&["intentions"]));
    let registry = compose(&config);
    assert!(!registry.has("intentions"));
    assert_eq!(registry.features().count(), OPTIONAL.len() - 1);
    assert!(!registry.manifest().contains(&"intentions".to_string()));
    assert_eq!(registry.manifest(), config.modules.manifest());
    assert!(registry.admin_command("intention").is_none());
}

#[test]
fn disabled_dashboards_teams_and_stories_are_never_registered_and_open_nothing() {
    let config = config_with("no-dts", without(&["dashboards", "teams", "stories"]));
    let registry = compose(&config);
    for key in ["dashboards", "teams", "stories"] {
        assert!(!registry.has(key), "{key}");
        assert!(!registry.manifest().contains(&key.to_string()), "{key}");
    }
    assert_eq!(registry.manifest(), config.modules.manifest());
    assert!(registry.service::<clarp_teams::Desk>().is_none());
    assert!(registry.admin_command("leader-decision").is_none());
    assert!(registry.agent_tool("pod-story").is_none());
    assert!(registry.agent_tool("clarp-story").is_none());
    assert!(!registry.advertises("teams"));
    assert!(
        !config.data_dir.join("teams.db").exists(),
        "teams.db must not be opened when Teams is off"
    );
    // The others are still there.
    assert!(registry.has("intentions") && registry.has("janitors"));
}

#[test]
fn disabled_oracle_goals_and_janitors_are_never_registered_and_withhold_their_features() {
    let config = config_with("no-ogj", without(&["oracle", "goals", "janitors"]));
    let registry = compose(&config);
    for key in ["oracle", "goals", "janitors"] {
        assert!(!registry.has(key), "{key}");
    }
    for capability in oracle::CAPABILITIES.iter().chain(janitors::CAPABILITIES) {
        assert!(!registry.advertises(capability), "{capability}");
    }
    assert!(registry.advertises("teams"));
    assert_eq!(registry.manifest(), config.modules.manifest());
}

#[test]
fn every_preset_publishes_the_manifest_of_its_modules() {
    for preset in [Preset::Minimal, Preset::Standard, Preset::Full] {
        let name = format!("preset-{}", preset.as_str());
        let config = config_with(&name, ModulesConfig::from_preset(preset));
        let registry = compose(&config);
        assert_eq!(registry.manifest(), config.modules.manifest(), "{preset:?}");
        if preset != Preset::Full {
            assert_eq!(registry.features().count(), 0, "{preset:?}");
        }
    }
}

#[test]
fn a_disabled_feature_is_not_built_and_its_capabilities_are_withheld() {
    let tables = MemKeyValue::new();
    let before = BUILT.load(Ordering::SeqCst);
    let off = config_with("probe-off", ModulesConfig::from_preset(Preset::Standard));
    let build = FeatureBuild {
        config: &off,
        tables: &tables,
    };
    let registry = HostFeatureRegistry::compose_from(PROBE_CATALOG, &build).unwrap();
    assert_eq!(
        BUILT.load(Ordering::SeqCst),
        before,
        "a disabled feature was built"
    );
    assert!(!registry.has("teams"));
    assert!(!registry.advertises("teams"));
    assert!(registry.advertises("module_manifest"));
    assert!(!registry.manifest().contains(&"teams".to_string()));

    let on = config_with("probe-on", ModulesConfig::full());
    let build = FeatureBuild {
        config: &on,
        tables: &tables,
    };
    let registry = HostFeatureRegistry::compose_from(PROBE_CATALOG, &build).unwrap();
    assert_eq!(BUILT.load(Ordering::SeqCst), before + 1);
    assert!(registry.has("teams"));
    assert!(registry.advertises("teams"));
    assert!(registry.manifest().contains(&"teams".to_string()));
}

#[test]
fn a_feature_that_cannot_build_stops_the_composition() {
    fn refuses(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
        Err("teams.db cannot be opened".into())
    }
    const REFUSING: &[FeatureEntry] = &[FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Teams,
            capabilities: &[],
            event_kinds: &EventKinds::NONE,
            shared_parts: &[],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[],
        build: refuses,
    }];
    let tables = MemKeyValue::new();
    let config = config_with("refusing", ModulesConfig::full());
    let build = FeatureBuild {
        config: &config,
        tables: &tables,
    };
    let refused = HostFeatureRegistry::compose_from(REFUSING, &build);
    assert_eq!(refused.err().as_deref(), Some("teams.db cannot be opened"));
}

#[test]
fn every_event_a_feature_declares_is_owned_by_it_whether_or_not_it_is_registered() {
    for (event, module) in [
        (json!({"type": "dashboard-updated"}), Module::Dashboards),
        (
            json!({"type": "artifact-updated", "artifact_type": "dashboard"}),
            Module::Dashboards,
        ),
        (json!({"type": "team-updated"}), Module::Teams),
        (
            json!({"type": "agent-roster", "kind": "teams-x"}),
            Module::Teams,
        ),
        (json!({"type": "story-published"}), Module::Stories),
        (
            json!({"type": "artifact-updated", "artifact_type": "story"}),
            Module::Stories,
        ),
        (json!({"type": "intention-updated"}), Module::Intentions),
        (json!({"type": "goal-updated"}), Module::Goals),
        (json!({"type": "task-plan-updated"}), Module::Goals),
        (
            json!({"type": "agent-roster", "kind": "janitor-changed"}),
            Module::Janitors,
        ),
        (json!({"type": "orchestrator-decision"}), Module::Oracle),
        (json!({"type": "oracle_v2.session"}), Module::Oracle),
        (json!({"type": "agent-ring"}), Module::Calls),
        (json!({"type": "group-call"}), Module::Calls),
        (json!({"type": "call_ended"}), Module::Calls),
        (json!({"type": "call-opened"}), Module::Calls),
        (json!({"type": "agent_live.turn"}), Module::Calls),
        (json!({"type": "audio"}), Module::Voice),
        (json!({"type": "tts-error"}), Module::Voice),
        (
            json!({"type": "agent-roster", "kind": "voice-changed"}),
            Module::Voice,
        ),
        (json!({"type": "meeting-started"}), Module::Meetings),
        (json!({"type": "meetings-changed"}), Module::Meetings),
        (json!({"type": "meeting_ended"}), Module::Meetings),
        (json!({"type": "podcast-started"}), Module::Podcasts),
        (json!({"type": "podcasts-changed"}), Module::Podcasts),
        (json!({"type": "podcast_ready"}), Module::Podcasts),
        (
            json!({"type": "artifact-updated", "artifact_type": "podcast"}),
            Module::Podcasts,
        ),
        (
            json!({"type": "artifact-updated", "kind": "podcast"}),
            Module::Podcasts,
        ),
        (json!({"type": "car-mode-on"}), Module::CarMode),
        (json!({"type": "car_mode-off"}), Module::CarMode),
        (json!({"type": "car_mode_on"}), Module::CarMode),
        (json!({"type": "watch-sync"}), Module::Watch),
        (json!({"type": "watch_ping"}), Module::Watch),
        (json!({"type": "flic-click"}), Module::Flic),
        (json!({"type": "flic_double"}), Module::Flic),
    ] {
        assert_eq!(event_module(&event), Some(module), "{event}");
    }
    // Core events and non-matching names are not owned by any optional feature.
    for event in [
        json!({"type": "transcript-updated"}),
        json!({"type": "agent-roster", "kind": "agent-created"}),
        json!({"type": "artifact-updated", "artifact_id": "a1"}),
        json!({"type": "goals"}),
        json!({"type": "calls"}),
        json!({"type": "audio-x"}),
        json!({"type": "podcast"}),
        json!({"type": "watch"}),
        json!({"type": "flic"}),
    ] {
        assert_eq!(event_module(&event), None, "{event}");
    }
    // No two features claim the same event.
    for (i, a) in CATALOG.iter().enumerate() {
        for b in &CATALOG[i + 1..] {
            let overlaps = a.descriptor.event_kinds.overlaps(b.descriptor.event_kinds);
            assert!(
                overlaps.is_empty(),
                "{} and {} overlap: {overlaps:?}",
                a.descriptor.id(),
                b.descriptor.id()
            );
        }
    }
}

#[test]
fn disabled_calls_voice_and_meetings_are_never_registered_and_prepare_no_speech() {
    let config = config_with("no-cvm", without(&["calls", "voice", "meetings"]));
    assert!(!wants_shared(&config, speech::SPEECH_KEY));
    let registry = compose(&config);
    for key in ["calls", "voice", "meetings"] {
        assert!(!registry.has(key), "{key}");
        assert!(!registry.manifest().contains(&key.to_string()), "{key}");
    }
    assert_eq!(registry.manifest(), config.modules.manifest());
    assert!(
        registry
            .service::<crate::calls::opening_launch::Gate>()
            .is_none()
    );
    assert!(!registry.shares(speech::SPEECH_KEY));
    assert!(!registry.shares(speech::GENERATION_KEY));
    assert!(
        !config.data_dir.join("backups").exists(),
        "the listen-first generation must not be made while Calls and Voice are off"
    );
    // Their events are still theirs, so `/events` leaves them out while they are off.
    assert_eq!(
        event_module(&json!({"type": "agent-ring"})),
        Some(Module::Calls)
    );
    assert_eq!(event_module(&json!({"type": "audio"})), Some(Module::Voice));
    assert!(registry.has("teams") && registry.has("goals"));
}

#[test]
fn a_shared_part_is_prepared_once_for_every_feature_that_declares_it() {
    // Calls and Voice both declare the generation; Meetings only the speech.
    let config = config_with("speech-full", ModulesConfig::full());
    let registry = compose(&config);
    assert_eq!(registry.shared.len(), 2);
    assert!(config.data_dir.join("backups").is_dir());

    let config = config_with("meetings-only", without(&["calls", "voice"]));
    assert!(wants_shared(&config, speech::SPEECH_KEY));
    let registry = compose(&config);
    assert!(registry.has("meetings"));
    assert!(registry.shares(speech::SPEECH_KEY));
    assert!(!registry.shares(speech::GENERATION_KEY));
    assert!(!config.data_dir.join("backups").exists());
    assert!(
        registry
            .service::<crate::calls::opening_launch::Gate>()
            .is_none()
    );

    let config = config_with("voice-only", without(&["calls", "meetings"]));
    let registry = compose(&config);
    assert!(registry.shares(speech::SPEECH_KEY));
    assert!(registry.shares(speech::GENERATION_KEY));
    assert!(config.data_dir.join("backups").is_dir());
}

#[test]
fn disabled_events_only_features_are_never_registered_and_still_classify_events() {
    let config = config_with(
        "no-events-only",
        without(&["podcasts", "car_mode", "watch", "flic"]),
    );
    let registry = compose(&config);
    for key in ["podcasts", "car_mode", "watch", "flic"] {
        assert!(!registry.has(key), "{key}");
        assert!(!registry.manifest().contains(&key.to_string()), "{key}");
    }
    assert_eq!(registry.features().count(), OPTIONAL.len() - 4);
    assert_eq!(registry.manifest(), config.modules.manifest());
    // Their events remain classified so `/events` filters them out while they are off.
    assert_eq!(
        crate::hub::event_module(&json!({"type": "podcast-ready"})),
        Some(Module::Podcasts)
    );
    assert_eq!(
        crate::hub::event_module(&json!({"type": "car_mode_on"})),
        Some(Module::CarMode)
    );
    assert_eq!(
        crate::hub::event_module(&json!({"type": "watch-sync"})),
        Some(Module::Watch)
    );
    assert_eq!(
        crate::hub::event_module(&json!({"type": "flic_click"})),
        Some(Module::Flic)
    );
}

/// The Host's boot and router never ask `[modules]` whether a module is on: what an optional
/// module adds is a feature of the catalog, mounted, started and recovered through the
/// registry. Fails as soon as a check of a module comes back into either.
#[test]
fn the_boot_and_the_router_never_check_a_module() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![src.join("main.rs"), src.join("edge.rs")];
    let mut sliced = Vec::new();
    FeatureBoundaryAudit::collect_rs_files(&src.join("edge"), &mut sliced).unwrap();
    sliced.sort();
    assert!(!sliced.is_empty());
    files.extend(sliced);
    if let Err(violations) = FeatureBoundaryAudit::audit_no_module_checks(&files) {
        panic!("{}", violations.join("\n"));
    }
}

/// Non-test Rust source files across all workspace crates under `server-rs/crates/` stay
/// at or below 750 lines so monoliths do not grow back after modularization.
#[test]
fn no_workspace_source_file_exceeds_750_lines() {
    const MIN_CRATES: usize = 43;
    const MAX_LINES: usize = 750;
    let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let report =
        FeatureBoundaryAudit::audit_source_line_ceiling(crates_dir, MIN_CRATES, MAX_LINES).unwrap();
    assert!(
        report.offenders.is_empty(),
        "non-test source files exceeding {MAX_LINES} lines (checked {} files across {} crates, max observed {}):\n{}",
        report.files_checked,
        report.crate_count,
        report.max_observed_lines,
        report.offenders.join("\n")
    );
}

fn collect_manifest_dep_names(table: &toml::Table, out: &mut Vec<String>) {
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(deps) = table.get(section).and_then(toml::Value::as_table) {
            for (name, spec) in deps {
                out.push(name.clone());
                if let Some(pkg) = spec
                    .as_table()
                    .and_then(|t| t.get("package"))
                    .and_then(toml::Value::as_str)
                {
                    out.push(pkg.to_string());
                }
            }
        }
    }
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        for target_spec in targets.values() {
            if let Some(target_table) = target_spec.as_table() {
                collect_manifest_dep_names(target_table, out);
            }
        }
    }
}

/// SOLID plug-and-play feature isolation guard: the feature SDK and standalone feature domain
/// crates must never depend on `clarp-host` or `axum` in their `Cargo.toml` (and pure sync
/// crates must also never pull in `tokio`), keeping domain tests isolated and compile times fast.
#[test]
fn standalone_feature_crates_never_depend_on_host_or_axum() {
    const STANDALONE_FEATURES: &[&str] = &[
        "clarp-feature-sdk",
        "clarp-stories",
        "clarp-janitors",
        "clarp-oracle",
        "clarp-calls",
        "clarp-meetings",
        "clarp-artifacts",
        "clarp-voice",
        "clarp-goals-domain",
        "clarp-org",
        "clarp-vocabulary",
        "clarp-dashboards",
        "clarp-intentions",
        "clarp-teams",
        "clarp-schedules",
        "clarp-skills",
        "clarp-quota",
        "clarp-privacy",
        "clarp-push",
        "clarp-hygiene",
        "clarp-search",
        "clarp-experience",
        "clarp-transit",
        "clarp-heard",
        "clarp-connector",
    ];
    const ZERO_TOKIO_FEATURES: &[&str] = &[
        "clarp-feature-sdk",
        "clarp-stories",
        "clarp-janitors",
        "clarp-oracle",
        "clarp-calls",
        "clarp-meetings",
        "clarp-artifacts",
        "clarp-voice",
        "clarp-goals-domain",
        "clarp-org",
        "clarp-vocabulary",
        "clarp-dashboards",
        "clarp-intentions",
        "clarp-schedules",
        "clarp-skills",
        "clarp-quota",
        "clarp-privacy",
        "clarp-push",
        "clarp-hygiene",
        "clarp-search",
        "clarp-experience",
        "clarp-transit",
        "clarp-heard",
        "clarp-connector",
    ];
    const FORBIDDEN: &[&str] = &["clarp-host", "axum"];

    let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap();
    let mut violations = Vec::new();
    for crate_name in STANDALONE_FEATURES {
        let manifest_path = crates_dir.join(crate_name).join("Cargo.toml");
        let text = std::fs::read_to_string(&manifest_path)
            .unwrap_or_else(|e| panic!("missing {}: {e}", manifest_path.display()));
        let table: toml::Table = toml::from_str(&text)
            .unwrap_or_else(|e| panic!("invalid TOML in {}: {e}", manifest_path.display()));
        let mut deps = Vec::new();
        collect_manifest_dep_names(&table, &mut deps);
        violations.extend(FeatureBoundaryAudit::audit_crate_dependencies(
            crate_name,
            &deps,
            ZERO_TOKIO_FEATURES.contains(crate_name),
            FORBIDDEN,
        ));
    }
    assert!(
        violations.is_empty(),
        "standalone feature isolation boundary violated:\n{}",
        violations.join("\n")
    );
}

/// Comprehensive feature catalog parity and isolation guard:
/// 1. Every optional `Module` in `clarp-protocol` maps 1:1 to a `PodHostFeature` descriptor in
///    `CATALOG` (and `CATALOG_DESCRIPTORS`).
/// 2. Zero duplicate feature IDs and zero duplicate or overlapping event prefixes.
/// 3. Zero route-table panics when composing and mounting `all_enabled`, `minimal` (all optional
///    off), and each single-feature-enabled preset.
#[test]
fn feature_catalog_full_parity_and_isolation() {
    use std::collections::HashSet;

    // 1. 1:1 parity between Module::OPTIONAL and CATALOG / CATALOG_DESCRIPTORS.
    assert_eq!(CATALOG.len(), Module::OPTIONAL.len());
    assert_eq!(CATALOG_DESCRIPTORS.len(), Module::OPTIONAL.len());
    let mut catalog_modules: Vec<Module> = CATALOG.iter().map(|e| e.descriptor.module).collect();
    catalog_modules.sort();
    assert_eq!(
        catalog_modules.as_slice(),
        &Module::OPTIONAL,
        "CATALOG must map 1:1 to clarp_protocol::modules::Module::OPTIONAL"
    );

    // 2. Zero duplicate feature IDs and zero duplicate/overlapping event prefixes.
    FeatureBoundaryAudit::audit_catalog(&CATALOG_DESCRIPTORS).unwrap();
    let mut seen_ids = HashSet::new();
    let mut seen_exact_events = HashSet::new();
    let mut seen_prefixes = HashSet::new();
    for entry in CATALOG {
        let id = entry.descriptor.id();
        assert!(seen_ids.insert(id), "duplicate feature id in CATALOG: {id}");
        for &exact in entry.descriptor.event_kinds.exact {
            assert!(
                seen_exact_events.insert(exact),
                "duplicate exact event '{exact}' declared by {id}"
            );
        }
        for &prefix in entry.descriptor.event_kinds.prefixes {
            assert!(
                seen_prefixes.insert(prefix),
                "duplicate event prefix '{prefix}' declared by {id}"
            );
        }
    }
    for (i, a) in CATALOG.iter().enumerate() {
        for b in &CATALOG[i + 1..] {
            let overlaps = a.descriptor.event_kinds.overlaps(b.descriptor.event_kinds);
            assert!(
                overlaps.is_empty(),
                "event prefix overlap between {} and {}: {overlaps:?}",
                a.descriptor.id(),
                b.descriptor.id()
            );
        }
    }

    // 3. Zero route-table panics for all_enabled, minimal, and every single-feature preset.
    let tables = MemKeyValue::new();

    // all_enabled (Preset::Full)
    let full_cfg = config_with("parity-full", ModulesConfig::full());
    let full_reg = HostFeatureRegistry::compose(&FeatureBuild {
        config: &full_cfg,
        tables: &tables,
    })
    .unwrap();
    assert_eq!(full_reg.features().count(), Module::OPTIONAL.len());
    let _full_router = full_reg.routes();
    let _ = std::fs::remove_dir_all(&full_cfg.data_dir);

    // minimal (all optional off)
    let min_cfg = config_with("parity-minimal", ModulesConfig::from_preset(Preset::Minimal));
    let min_reg = HostFeatureRegistry::compose(&FeatureBuild {
        config: &min_cfg,
        tables: &tables,
    })
    .unwrap();
    assert_eq!(min_reg.features().count(), 0);
    let _min_router = min_reg.routes();
    let _ = std::fs::remove_dir_all(&min_cfg.data_dir);

    // Each single optional feature enabled in isolation on top of Preset::Minimal.
    for module in Module::OPTIONAL {
        let mut modules = ModulesConfig::from_preset(Preset::Minimal);
        modules.apply_overrides(&[module.key().to_string()], &[]);
        let single_cfg = config_with(&format!("parity-only-{}", module.key()), modules);
        let single_reg = HostFeatureRegistry::compose(&FeatureBuild {
            config: &single_cfg,
            tables: &tables,
        })
        .unwrap();
        assert_eq!(
            single_reg.features().count(),
            1,
            "expected exactly 1 feature enabled for {}",
            module.key()
        );
        assert!(single_reg.has(module.key()));
        let _single_router = single_reg.routes();
        let _ = std::fs::remove_dir_all(&single_cfg.data_dir);
    }
}

/// Automated open-source privacy boundary guard: scans repository source, docs,
/// config, and fixture files so personal hostnames, real tailnet domains,
/// personal home paths, and employer/colleague identifiers never regress into
/// tracked files.
#[test]
fn no_personal_or_corp_identifiers_in_tracked_files() {
    use std::path::{Path, PathBuf};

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
        concat!("ha", "zel-74f6"),
        concat!("ar", "nie-85ef"),
        concat!("jas", "per-050b"),
        concat!("maxi", "mus-6c37"),
    ];

    fn collect_text_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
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

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let server_root = manifest_dir.join("../..");
    let repo_root = manifest_dir.join("../../..");
    let scan_root = if repo_root.join("AGENTS.md").is_file() {
        repo_root
    } else {
        server_root
    };

    let mut files = Vec::new();
    collect_text_files(&scan_root, &mut files);
    files.sort();
    assert!(
        files.len() >= 100,
        "expected >= 100 files under {}, found {}",
        scan_root.display(),
        files.len()
    );

    let mut violations = Vec::new();
    let mut files_checked = 0usize;
    for path in &files {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        if bytes.contains(&0) {
            continue;
        }
        files_checked += 1;
        let text = String::from_utf8_lossy(&bytes);
        let rel = path.strip_prefix(&scan_root).unwrap_or(path).display();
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
        "expected >= 100 text files scanned, checked {files_checked}"
    );
    assert!(
        violations.is_empty(),
        "privacy boundary violations found ({} hits across {files_checked} files):\n{}",
        violations.len(),
        violations.join("\n")
    );
}
