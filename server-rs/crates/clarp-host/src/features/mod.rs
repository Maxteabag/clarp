//! Optional Host features, composed once at boot (`PodHostFeature`, `HostFeatureRegistry`).
//!
//! An optional product module of the Host (one of the `[modules]` keys of `modules.rs`) that has
//! been made a feature implements [`PodHostFeature`] and has one entry in [`CATALOG`], the single
//! composition root. At boot [`HostFeatureRegistry::compose`] reads the resolved `[modules]`
//! once and builds the features whose module is enabled. From then on the core asks the
//! registry, never a module's name:
//!
//! - the router merges [`HostFeatureRegistry::routes`], so a disabled feature has no route and its
//!   paths fall through to the Host's 404;
//! - the start calls [`HostFeatureRegistry::at_start`] before it waits for the agents' rows, and
//!   [`HostFeatureRegistry::start_workers`] once it has opened them, so a disabled feature
//!   prepares and spawns nothing;
//! - hub events reach [`PodHostFeature::on_event`] through one dispatcher task, spawned only when
//!   a registered feature listens;
//! - `clarp-admin <command>` is offered to the feature that claims the command, and an agent's
//!   tool (`clarp-story`) to the feature that claims the tool;
//! - the hub asks [`event_module`] which feature owns an event, from the [`EventKinds`] each
//!   catalogued feature declares, so `/events` filters a feature's events without naming it;
//! - what a feature opens for the rest of the Host (the Teams desk) is found by its type with
//!   [`HostFeatureRegistry::service`];
//! - `GET /server-info` publishes [`HostFeatureRegistry::manifest`] as `modules`, and leaves out of
//!   its features every capability a feature that is not registered claims
//!   ([`HostFeatureRegistry::advertises`]).
//!
//! A disabled feature is never constructed: the catalog holds a function that builds it and the
//! static facts the registry needs about it while it is off (its module and the capabilities it
//! claims), and nothing else.
//!
//! The modules that are not features yet are carried as they were (`legacy` below): enabled by
//! `[modules]` and published in the manifest, with their routes and workers still wired by the
//! core. Each one moves into the catalog as it becomes a feature.

pub mod dashboards;
pub mod goals;
pub mod intentions;
pub mod janitors;
pub mod oracle;
pub mod stories;
pub mod teams;

use std::any::Any;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use axum::Router;
use clarp_ports::kv::KeyValueEngine;
use futures_util::future::BoxFuture;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::config::Config;
use crate::edge::App;
use crate::hub::Published;
use crate::modules::Module;
use crate::tools::{ToolAnswer, ToolCall};

/// What a feature is built with: the Host's configuration, and the engine of its key-value
/// stores for a feature that keeps one of its own (`teams.db`).
pub struct FeatureBuild<'a> {
    pub config: &'a Config,
    pub tables: &'a dyn KeyValueEngine,
}

/// What a running feature is handed when the Host starts its workers.
pub struct FeatureContext<'a> {
    pub app: &'a App,
}

/// The hub events a feature owns, by their `type` (and, for the two core types that carry
/// several modules' changes, by their sub-kind): `/events` leaves them out of a stream that
/// excludes the feature, or of every stream while the feature is off.
#[derive(Debug, PartialEq, Eq)]
pub struct EventKinds {
    /// Whole `type`s.
    pub exact: &'static [&'static str],
    /// `type` prefixes.
    pub prefixes: &'static [&'static str],
    /// Prefixes of the `kind` of an `agent-roster` event.
    pub roster_prefixes: &'static [&'static str],
    /// `artifact_type` (or `kind`) values of an `artifact-updated` event.
    pub artifact_types: &'static [&'static str],
}

impl EventKinds {
    /// A feature that owns no event.
    pub const NONE: Self = Self {
        exact: &[],
        prefixes: &[],
        roster_prefixes: &[],
        artifact_types: &[],
    };

    fn owns_type(&self, kind: &str) -> bool {
        self.exact.contains(&kind) || self.prefixes.iter().any(|p| kind.starts_with(p))
    }

    fn owns_roster(&self, sub: &str) -> bool {
        self.roster_prefixes.iter().any(|p| sub.starts_with(p))
    }

    fn owns_artifact(&self, sub: &str) -> bool {
        self.artifact_types.contains(&sub)
    }
}

/// The catalogued feature that owns a hub event, whether or not it is registered: the hub
/// tags the event with it when it is published, and `/events` filters by that tag. `None` for
/// an event no catalogued feature declares (a core event, or a module that is not a feature
/// yet, which the hub classifies itself).
pub fn event_module(event: &Value) -> Option<Module> {
    let kind = event["type"].as_str().unwrap_or("");
    match kind {
        "agent-roster" => {
            let sub = event["kind"].as_str().unwrap_or("");
            owner_of(|kinds| kinds.owns_roster(sub))
        }
        "artifact-updated" => {
            let sub = event["artifact_type"]
                .as_str()
                .or_else(|| event["kind"].as_str())
                .unwrap_or("");
            owner_of(|kinds| kinds.owns_artifact(sub))
        }
        _ => owner_of(|kinds| kinds.owns_type(kind)),
    }
}

/// The first catalogued feature whose declared events `owns` accepts.
fn owner_of(owns: impl Fn(&EventKinds) -> bool) -> Option<Module> {
    CATALOG
        .iter()
        .find(|entry| owns(entry.event_kinds))
        .map(|entry| entry.module)
}

/// A change the core announces to every feature that listens, without knowing who does.
#[derive(Clone, Debug)]
pub enum HostEvent {
    /// An event of the hub, as it was published to the apps (a turn finished, a transcript
    /// moved, an agent archived, ...).
    Published(Arc<Published>),
    /// The dispatcher fell behind the hub and some events were dropped: a listener that keeps
    /// state from events reads afresh what it may have missed.
    Lagged,
}

/// An optional module of the Host, mounted and started only when its module is enabled.
pub trait PodHostFeature: Send + Sync {
    /// The module's key in `[modules]` and in `GET /server-info`'s `modules` (`modules.rs`).
    fn id(&self) -> &'static str;

    /// A core feature is part of every Host; `[modules]` cannot turn it off.
    fn is_core(&self) -> bool {
        false
    }

    /// The entries of the Host's `FEATURES` contract table this feature owns: advertised in
    /// `GET /server-info` only while the feature is registered.
    fn capabilities(&self) -> &'static [&'static str] {
        &[]
    }

    /// The hub events this feature owns: the same declaration as its catalog entry's.
    fn event_kinds(&self) -> &'static EventKinds {
        &EventKinds::NONE
    }

    /// What this feature opened for the rest of the Host, found by its type with
    /// [`HostFeatureRegistry::service`].
    fn service(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        None
    }

    /// The feature's routes, merged into the Host's router inside every guard of the core.
    fn routes(&self) -> Router<App> {
        Router::new()
    }

    /// Prepares what the start must have before it waits for every agent's row (the janitors a
    /// Host has of its own). Called once, after the Host has begun to answer.
    fn at_start<'a>(&'a self, _ctx: &'a FeatureContext<'a>) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// Starts the feature's background loops and timers. Called once, after the Host has opened
    /// its agents.
    fn start_workers(&self, _ctx: &FeatureContext<'_>) {}

    /// Whether the feature wants [`PodHostFeature::on_event`]; asked after its workers started.
    /// When no feature listens, no dispatcher task runs.
    fn listens(&self) -> bool {
        false
    }

    /// Called for every hub event, in order, on the dispatcher's task. Must not block.
    fn on_event(&self, _event: &HostEvent) {}

    /// The `clarp-admin` command this feature answers, if any (`clarp-admin <command> ...`).
    fn admin_command(&self) -> Option<&'static str> {
        None
    }

    /// Answers `clarp-admin <admin_command> <args>`.
    fn run_admin_command<'a>(
        &'a self,
        _app: &'a App,
        _call: &'a ToolCall,
        _args: &'a [String],
    ) -> BoxFuture<'a, ToolAnswer> {
        Box::pin(async { ToolAnswer::said(2, "this feature has no command") })
    }

    /// The agent tool this feature answers (`clarp-story`), if any.
    fn agent_tool(&self) -> Option<&'static str> {
        None
    }

    /// Answers a call of [`PodHostFeature::agent_tool`].
    fn run_agent_tool<'a>(&'a self, _app: &'a App, _call: &'a ToolCall) -> BoxFuture<'a, ToolAnswer> {
        Box::pin(async { ToolAnswer::said(2, "this feature has no tool") })
    }
}

/// One feature this build can run: what the registry knows of it without building it.
pub struct FeatureEntry {
    /// The `[modules]` module the feature is.
    pub module: Module,
    /// The `FEATURES` entries it owns, withheld from `GET /server-info` while it is off. The
    /// same list its [`PodHostFeature::capabilities`] answers.
    pub capabilities: &'static [&'static str],
    /// The hub events it owns, filtered from `/events` while it is off. The same declaration
    /// its [`PodHostFeature::event_kinds`] answers.
    pub event_kinds: &'static EventKinds,
    /// Builds the feature; called only when its module is enabled. A feature that cannot open
    /// what it keeps stops the start, as the Host's own stores do.
    pub build: fn(&FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String>,
}

/// Every optional Host feature: the one composition root. Adding a feature is one entry here
/// and its module of this folder; nothing else in the core names it.
pub const CATALOG: &[FeatureEntry] = &[
    FeatureEntry {
        module: Module::Dashboards,
        capabilities: dashboards::CAPABILITIES,
        event_kinds: &dashboards::EVENT_KINDS,
        build: dashboards::build,
    },
    FeatureEntry {
        module: Module::Goals,
        capabilities: goals::CAPABILITIES,
        event_kinds: &goals::EVENT_KINDS,
        build: goals::build,
    },
    FeatureEntry {
        module: Module::Intentions,
        capabilities: intentions::CAPABILITIES,
        event_kinds: &intentions::EVENT_KINDS,
        build: intentions::build,
    },
    FeatureEntry {
        module: Module::Janitors,
        capabilities: janitors::CAPABILITIES,
        event_kinds: &janitors::EVENT_KINDS,
        build: janitors::build,
    },
    FeatureEntry {
        module: Module::Oracle,
        capabilities: oracle::CAPABILITIES,
        event_kinds: &oracle::EVENT_KINDS,
        build: oracle::build,
    },
    FeatureEntry {
        module: Module::Stories,
        capabilities: stories::CAPABILITIES,
        event_kinds: &stories::EVENT_KINDS,
        build: stories::build,
    },
    FeatureEntry {
        module: Module::Teams,
        capabilities: teams::CAPABILITIES,
        event_kinds: &teams::EVENT_KINDS,
        build: teams::build,
    },
];

/// The features this Host runs, decided once at boot from its `[modules]`.
#[derive(Default)]
pub struct HostFeatureRegistry {
    features: Vec<Arc<dyn PodHostFeature>>,
    /// Enabled modules that are not features yet, published as they were.
    legacy: BTreeSet<Module>,
    /// Capabilities claimed by catalogued features that are not registered.
    withheld: HashSet<&'static str>,
}

impl HostFeatureRegistry {
    /// Builds the enabled features of `build.config.modules` from [`CATALOG`].
    pub fn compose(build: &FeatureBuild<'_>) -> Result<Self, String> {
        Self::compose_from(CATALOG, build)
    }

    fn compose_from(catalog: &[FeatureEntry], build: &FeatureBuild<'_>) -> Result<Self, String> {
        let mut registry = Self::default();
        for module in Module::ALL {
            let enabled = build.config.modules.is_enabled(module);
            match catalog.iter().find(|entry| entry.module == module) {
                Some(entry) if enabled => registry.features.push((entry.build)(build)?),
                Some(entry) => registry.withheld.extend(entry.capabilities.iter().copied()),
                None if enabled => {
                    registry.legacy.insert(module);
                }
                None => {}
            }
        }
        Ok(registry)
    }

    /// The registered features, in the order of `Module::ALL`.
    pub fn features(&self) -> impl Iterator<Item = &Arc<dyn PodHostFeature>> {
        self.features.iter()
    }

    /// Whether a feature with this module key is registered.
    pub fn has(&self, id: &str) -> bool {
        self.features.iter().any(|feature| feature.id() == id)
    }

    /// What a registered feature opened for the rest of the Host, by its type: `None` when the
    /// feature that opens it is off.
    pub fn service<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.features
            .iter()
            .filter_map(|feature| feature.service())
            .find_map(|service| service.downcast::<T>().ok())
    }

    /// Sorted module keys for `GET /server-info`'s `modules`: the registered features and the
    /// enabled modules that are not features yet.
    pub fn manifest(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .legacy
            .iter()
            .map(|module| module.key())
            .chain(self.features.iter().map(|feature| feature.id()))
            .map(str::to_owned)
            .collect();
        keys.sort();
        keys
    }

    /// Whether `GET /server-info` may advertise this entry of `FEATURES`: not when a feature
    /// that is not registered owns it.
    pub fn advertises(&self, capability: &str) -> bool {
        !self.withheld.contains(capability)
    }

    /// The routes of every registered feature, to be merged into the Host's router.
    pub fn routes(&self) -> Router<App> {
        self.features.iter().fold(Router::new(), |router, feature| {
            router.merge(feature.routes())
        })
    }

    /// Runs every registered feature's preparation of the start, in order.
    pub async fn at_start(&self, app: &App) {
        let ctx = FeatureContext { app };
        for feature in &self.features {
            feature.at_start(&ctx).await;
        }
    }

    /// Starts every registered feature's workers, then the event dispatcher when one listens.
    pub fn start_workers(&self, app: &App) {
        let ctx = FeatureContext { app };
        for feature in &self.features {
            feature.start_workers(&ctx);
        }
        let listeners: Vec<Arc<dyn PodHostFeature>> = self
            .features
            .iter()
            .filter(|feature| feature.listens())
            .cloned()
            .collect();
        if listeners.is_empty() {
            return;
        }
        let (_, events) = app.hub.subscribe(None);
        tokio::spawn(dispatch(events, listeners));
    }

    /// The registered feature that answers `clarp-admin <command>`.
    pub fn admin_command(&self, command: &str) -> Option<&Arc<dyn PodHostFeature>> {
        self.features
            .iter()
            .find(|feature| feature.admin_command() == Some(command))
    }

    /// The registered feature that answers the agent tool `tool`.
    pub fn agent_tool(&self, tool: &str) -> Option<&Arc<dyn PodHostFeature>> {
        self.features
            .iter()
            .find(|feature| feature.agent_tool() == Some(tool))
    }
}

/// Hands every hub event to the features that listen, until the hub closes.
async fn dispatch(
    mut events: broadcast::Receiver<Arc<Published>>,
    listeners: Vec<Arc<dyn PodHostFeature>>,
) {
    loop {
        let event = match events.recv().await {
            Ok(published) => HostEvent::Published(published),
            Err(broadcast::error::RecvError::Lagged(_)) => HostEvent::Lagged,
            Err(broadcast::error::RecvError::Closed) => return,
        };
        for listener in &listeners {
            listener.on_event(&event);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use clarp_store_mem::MemKeyValue;
    use serde_json::json;

    use super::*;
    use crate::modules::{ModulesConfig, Preset};

    /// A Host's configuration over its own folder, with `modules`.
    fn config_with(name: &str, modules: ModulesConfig) -> Config {
        let dir = std::env::temp_dir().join(format!("clarp-features-{name}-{}", std::process::id()));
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
        module: Module::Teams,
        capabilities: &["teams"],
        event_kinds: &EventKinds::NONE,
        build: build_probe,
    }];

    /// The modules Wave 2 moved behind the registry, with what each must leave when it is off.
    const MIGRATED: [Module; 7] = [
        Module::Dashboards,
        Module::Goals,
        Module::Intentions,
        Module::Janitors,
        Module::Oracle,
        Module::Stories,
        Module::Teams,
    ];

    #[test]
    fn every_catalog_entry_builds_the_feature_it_describes() {
        let config = config_with("catalog", ModulesConfig::full());
        let tables = MemKeyValue::new();
        let build = FeatureBuild {
            config: &config,
            tables: &tables,
        };
        for entry in CATALOG {
            let feature = (entry.build)(&build).unwrap();
            assert_eq!(feature.id(), entry.module.key());
            assert_eq!(feature.is_core(), entry.module.is_core());
            assert_eq!(feature.capabilities(), entry.capabilities);
            assert_eq!(feature.event_kinds(), entry.event_kinds);
        }
        let mut modules: Vec<Module> = CATALOG.iter().map(|entry| entry.module).collect();
        modules.sort();
        assert_eq!(modules, MIGRATED, "one catalog entry per migrated module");
    }

    #[test]
    fn full_profile_registers_every_migrated_feature_and_publishes_the_same_manifest() {
        let config = config_with("full", ModulesConfig::full());
        let registry = compose(&config);
        for module in MIGRATED {
            assert!(registry.has(module.key()), "{module:?}");
        }
        assert_eq!(registry.manifest(), config.modules.manifest());
        assert!(registry.admin_command("intention").is_some());
        assert!(registry.admin_command("leader-decision").is_some());
        assert!(registry.agent_tool("clarp-story").is_some());
        assert!(registry.agent_tool("clarp-admin").is_none());
        assert!(registry.service::<clarp_teams::Desk>().is_some());
        assert!(config.data_dir.join("teams.db").is_file());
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
        assert_eq!(registry.features().count(), MIGRATED.len() - 1);
        assert!(!registry.manifest().contains(&"intentions".to_string()));
        assert_eq!(registry.manifest(), config.modules.manifest());
        assert!(registry.admin_command("intention").is_none());
    }

    #[test]
    fn disabled_dashboards_teams_and_stories_are_never_registered_and_open_nothing() {
        let config = config_with(
            "no-dts",
            without(&["dashboards", "teams", "stories"]),
        );
        let registry = compose(&config);
        for key in ["dashboards", "teams", "stories"] {
            assert!(!registry.has(key), "{key}");
            assert!(!registry.manifest().contains(&key.to_string()), "{key}");
        }
        assert_eq!(registry.manifest(), config.modules.manifest());
        assert!(registry.service::<clarp_teams::Desk>().is_none());
        assert!(registry.admin_command("leader-decision").is_none());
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
            module: Module::Teams,
            capabilities: &[],
            event_kinds: &EventKinds::NONE,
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
            (json!({"type": "artifact-updated", "artifact_type": "dashboard"}), Module::Dashboards),
            (json!({"type": "team-updated"}), Module::Teams),
            (json!({"type": "agent-roster", "kind": "teams-x"}), Module::Teams),
            (json!({"type": "story-published"}), Module::Stories),
            (json!({"type": "artifact-updated", "artifact_type": "story"}), Module::Stories),
            (json!({"type": "intention-updated"}), Module::Intentions),
            (json!({"type": "goal-updated"}), Module::Goals),
            (json!({"type": "task-plan-updated"}), Module::Goals),
            (json!({"type": "agent-roster", "kind": "janitor-changed"}), Module::Janitors),
            (json!({"type": "orchestrator-decision"}), Module::Oracle),
            (json!({"type": "oracle_v2.session"}), Module::Oracle),
        ] {
            assert_eq!(event_module(&event), Some(module), "{event}");
        }
        // Core events, and the events of modules that are not features yet, are not a
        // feature's.
        for event in [
            json!({"type": "transcript-updated"}),
            json!({"type": "agent-roster", "kind": "agent-created"}),
            json!({"type": "agent-roster", "kind": "voice-changed"}),
            json!({"type": "artifact-updated", "artifact_type": "podcast"}),
            json!({"type": "artifact-updated", "artifact_id": "a1"}),
            json!({"type": "agent-ring"}),
            json!({"type": "goals"}),
        ] {
            assert_eq!(event_module(&event), None, "{event}");
        }
        // No two features claim the same event.
        for (i, a) in CATALOG.iter().enumerate() {
            for b in &CATALOG[i + 1..] {
                for prefix in a.event_kinds.prefixes.iter().chain(a.event_kinds.exact) {
                    assert!(!b.event_kinds.owns_type(prefix), "{prefix}");
                }
                for prefix in a.event_kinds.roster_prefixes {
                    assert!(!b.event_kinds.owns_roster(prefix), "{prefix}");
                }
                for kind in a.event_kinds.artifact_types {
                    assert!(!b.event_kinds.owns_artifact(kind), "{kind}");
                }
            }
        }
    }
}
