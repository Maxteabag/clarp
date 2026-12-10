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
//! - the start calls [`HostFeatureRegistry::at_start`] before it waits for the agents' rows,
//!   [`HostFeatureRegistry::at_door`] and [`HostFeatureRegistry::recover`] once it has passed
//!   the door, and [`HostFeatureRegistry::start_workers`] once it has opened them, so a disabled
//!   feature prepares, recovers and spawns nothing;
//! - what several features need once (the speech Voice, Calls and Meetings share) is a
//!   [`SharedPart`] each of them declares in its catalog entry: it is prepared, started and
//!   run once when any of them is on, and not at all when none is;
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
//! Every optional product module (all 14 non-baseline modules of `modules.rs`) is in [`CATALOG`].
//! The 5 baseline modules (`Module::STANDARD`: `chats`, `core`, `settings`, `updates`,
//! `notifications`) stay wired by the core and are carried in `HostFeatureRegistry.baseline`
//! when enabled; there is no legacy fallback.
//!
//! The Host's boot (`main.rs`) and router (`edge.rs` and `edge/**`) never ask `[modules]` whether
//! a module is enabled: a test below fails if one does.

pub mod calls;
pub mod dashboards;
pub mod events_only;
pub mod goals;
pub mod intentions;
pub mod janitors;
pub mod meetings;
pub mod oracle;
pub mod speech;
pub mod stories;
pub mod teams;
pub mod voice;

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
use crate::modules::{Module, ModulesManifest};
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
/// a core event that no catalogued feature declares.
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

    /// Recovers what the feature kept across a restart (the calls that were bound). Called once,
    /// after the start has passed the door and the core has recovered the agents' voices and
    /// portraits, and before the Host tells that calls are recovered. A failure stops the start.
    fn recover<'a>(&'a self, _ctx: &'a FeatureContext<'a>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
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
    fn run_agent_tool<'a>(
        &'a self,
        _app: &'a App,
        _call: &'a ToolCall,
    ) -> BoxFuture<'a, ToolAnswer> {
        Box::pin(async { ToolAnswer::said(2, "this feature has no tool") })
    }
}

/// Something several features need once, whichever of them are on: declared by each in its
/// catalog entry, prepared, started and run once by the registry when any of them is
/// registered, and never when none is.
pub trait SharedPart: Sync {
    /// Names the part, so that several features declaring it get it once.
    fn key(&self) -> &'static str;

    /// Prepares what the part needs before any feature is built, on the composition's thread
    /// (beside the Host's own stores being opened).
    fn prepare(&self, _build: &FeatureBuild<'_>) {}

    /// Called once the start has passed the door, before the core recovers what reads the part
    /// (the agents' voices read the voices' names).
    fn at_door<'a>(&'a self, _ctx: &'a FeatureContext<'a>) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    /// Starts the part's background loops, with the features' workers.
    fn start_workers(&self, _ctx: &FeatureContext<'_>) {}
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
    /// The parts it shares with other features (`speech.rs`).
    pub shared: &'static [&'static dyn SharedPart],
    /// Builds the feature; called only when its module is enabled. A feature that cannot open
    /// what it keeps stops the start, as the Host's own stores do.
    pub build: fn(&FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String>,
}

/// Every optional Host feature: the one composition root. Adding a feature is one entry here
/// and its module of this folder; nothing else in the core names it.
pub const CATALOG: &[FeatureEntry] = &[
    FeatureEntry {
        module: Module::Calls,
        capabilities: calls::CAPABILITIES,
        event_kinds: &calls::EVENT_KINDS,
        shared: &[&speech::GENERATION, &speech::SPEECH],
        build: calls::build,
    },
    FeatureEntry {
        module: Module::CarMode,
        capabilities: events_only::CAPABILITIES,
        event_kinds: &events_only::CAR_MODE_EVENTS,
        shared: &[],
        build: events_only::build_car_mode,
    },
    FeatureEntry {
        module: Module::Dashboards,
        capabilities: dashboards::CAPABILITIES,
        event_kinds: &dashboards::EVENT_KINDS,
        shared: &[],
        build: dashboards::build,
    },
    FeatureEntry {
        module: Module::Flic,
        capabilities: events_only::CAPABILITIES,
        event_kinds: &events_only::FLIC_EVENTS,
        shared: &[],
        build: events_only::build_flic,
    },
    FeatureEntry {
        module: Module::Goals,
        capabilities: goals::CAPABILITIES,
        event_kinds: &goals::EVENT_KINDS,
        shared: &[],
        build: goals::build,
    },
    FeatureEntry {
        module: Module::Intentions,
        capabilities: intentions::CAPABILITIES,
        event_kinds: &intentions::EVENT_KINDS,
        shared: &[],
        build: intentions::build,
    },
    FeatureEntry {
        module: Module::Janitors,
        capabilities: janitors::CAPABILITIES,
        event_kinds: &janitors::EVENT_KINDS,
        shared: &[],
        build: janitors::build,
    },
    FeatureEntry {
        module: Module::Meetings,
        capabilities: meetings::CAPABILITIES,
        event_kinds: &meetings::EVENT_KINDS,
        shared: &[&speech::SPEECH],
        build: meetings::build,
    },
    FeatureEntry {
        module: Module::Oracle,
        capabilities: oracle::CAPABILITIES,
        event_kinds: &oracle::EVENT_KINDS,
        shared: &[],
        build: oracle::build,
    },
    FeatureEntry {
        module: Module::Podcasts,
        capabilities: events_only::CAPABILITIES,
        event_kinds: &events_only::PODCASTS_EVENTS,
        shared: &[],
        build: events_only::build_podcasts,
    },
    FeatureEntry {
        module: Module::Stories,
        capabilities: stories::CAPABILITIES,
        event_kinds: &stories::EVENT_KINDS,
        shared: &[],
        build: stories::build,
    },
    FeatureEntry {
        module: Module::Teams,
        capabilities: teams::CAPABILITIES,
        event_kinds: &teams::EVENT_KINDS,
        shared: &[],
        build: teams::build,
    },
    FeatureEntry {
        module: Module::Voice,
        capabilities: voice::CAPABILITIES,
        event_kinds: &voice::EVENT_KINDS,
        shared: &[&speech::GENERATION, &speech::SPEECH],
        build: voice::build,
    },
    FeatureEntry {
        module: Module::Watch,
        capabilities: events_only::CAPABILITIES,
        event_kinds: &events_only::WATCH_EVENTS,
        shared: &[],
        build: events_only::build_watch,
    },
];

/// The features this Host runs, decided once at boot from its `[modules]`.
#[derive(Default)]
pub struct HostFeatureRegistry {
    features: Vec<Arc<dyn PodHostFeature>>,
    /// The parts the registered features share, each once, in the order first declared.
    shared: Vec<&'static dyn SharedPart>,
    /// Enabled baseline modules (`Module::STANDARD`: always-on core + updates/notifications),
    /// wired by the core rather than registered as optional features.
    baseline: BTreeSet<Module>,
    /// Capabilities claimed by catalogued features that are not registered.
    withheld: HashSet<&'static str>,
}

impl HostFeatureRegistry {
    /// Builds the enabled features of `build.config.modules` from [`CATALOG`].
    pub fn compose(build: &FeatureBuild<'_>) -> Result<Self, String> {
        Self::compose_from(CATALOG, build)
    }

    fn compose_from(catalog: &[FeatureEntry], build: &FeatureBuild<'_>) -> Result<Self, String> {
        let mut registry = Self {
            shared: shared_parts(catalog, build.config),
            ..Self::default()
        };
        for part in &registry.shared {
            part.prepare(build);
        }
        for module in Module::ALL {
            let enabled = build.config.modules.is_enabled(module);
            if let Some(entry) = catalog.iter().find(|entry| entry.module == module) {
                if enabled {
                    registry.features.push((entry.build)(build)?);
                } else {
                    registry.withheld.extend(entry.capabilities.iter().copied());
                }
            } else if enabled && Module::STANDARD.contains(&module) {
                registry.baseline.insert(module);
            }
        }
        Ok(registry)
    }

    /// Whether a registered feature declared the shared part `key`.
    pub fn shares(&self, key: &str) -> bool {
        self.shared.iter().any(|part| part.key() == key)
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

    /// Typed wire manifest for `GET /server-info`'s `modules`: the enabled baseline modules and
    /// every registered optional feature.
    pub fn modules_manifest(&self) -> ModulesManifest {
        ModulesManifest::from(self.manifest())
    }

    /// Sorted module keys for `GET /server-info`'s `modules`: the enabled baseline modules and
    /// every registered optional feature.
    pub fn manifest(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .baseline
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

    /// Runs, once the start has passed the door, what the shared parts do there (the voices'
    /// names read before the agents' voices are).
    pub async fn at_door(&self, app: &App) {
        let ctx = FeatureContext { app };
        for part in &self.shared {
            part.at_door(&ctx).await;
        }
    }

    /// Runs every registered feature's recovery, in order; the first failure stops the start.
    pub async fn recover(&self, app: &App) -> Result<(), String> {
        let ctx = FeatureContext { app };
        for feature in &self.features {
            feature.recover(&ctx).await?;
        }
        Ok(())
    }

    /// Starts every shared part's and every registered feature's workers, then the event
    /// dispatcher when one listens.
    pub fn start_workers(&self, app: &App) {
        let ctx = FeatureContext { app };
        for part in &self.shared {
            part.start_workers(&ctx);
        }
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

/// The distinct shared parts of `catalog`'s features that `config` enables, in catalog order.
fn shared_parts(catalog: &[FeatureEntry], config: &Config) -> Vec<&'static dyn SharedPart> {
    let mut parts: Vec<&'static dyn SharedPart> = Vec::new();
    for entry in catalog {
        if !config.modules.is_enabled(entry.module) {
            continue;
        }
        for part in entry.shared {
            if !parts.iter().any(|kept| kept.key() == part.key()) {
                parts.push(*part);
            }
        }
    }
    parts
}

/// Whether `config` enables a catalogued feature that declares the shared part `key`: asked by
/// what is made before the registry is (the Host's own transcription worker is started only
/// for the speaking features).
pub fn wants_shared(config: &Config, key: &str) -> bool {
    shared_parts(CATALOG, config)
        .iter()
        .any(|part| part.key() == key)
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
        module: Module::Teams,
        capabilities: &["teams"],
        event_kinds: &EventKinds::NONE,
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
        assert_eq!(registry.manifest(), config.modules.manifest());
        assert!(registry.admin_command("intention").is_some());
        assert!(registry.admin_command("leader-decision").is_some());
        assert!(registry.agent_tool("clarp-story").is_some());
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

    fn collect_rs_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect_rs_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }

    /// The Host's boot and router never ask `[modules]` whether a module is on: what an optional
    /// module adds is a feature of the catalog, mounted, started and recovered through the
    /// registry. Fails as soon as a check of a module comes back into either.
    #[test]
    fn the_boot_and_the_router_never_check_a_module() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = vec![src.join("main.rs"), src.join("edge.rs")];
        let mut sliced = Vec::new();
        collect_rs_files(&src.join("edge"), &mut sliced);
        sliced.sort();
        assert!(!sliced.is_empty());
        files.extend(sliced);
        for file in files {
            let text = std::fs::read_to_string(&file).unwrap();
            for (at, _) in text.match_indices("is_enabled(") {
                let call = &text[at..];
                let call = &call[..call.find(')').unwrap_or(call.len())];
                assert!(
                    !call.contains("Module::"),
                    "{} checks a module ({call}): make it a PodHostFeature in features::CATALOG",
                    file.display()
                );
            }
            assert!(
                !text.contains("modules.is_enabled("),
                "{} asks [modules] directly: ask the feature registry",
                file.display()
            );
        }
    }

    fn collect_crate_src_dirs(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        let src_dir = dir.join("src");
        if dir.join("Cargo.toml").is_file() && src_dir.is_dir() {
            out.push(src_dir);
        }
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if !path.is_dir() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if matches!(name, "src" | "tests" | "target" | "benches" | "examples") {
                continue;
            }
            collect_crate_src_dirs(&path, out);
        }
    }

    /// Non-test Rust source files across all workspace crates under `server-rs/crates/` stay
    /// below 1,500 lines so monoliths do not grow back after modularization.
    #[test]
    fn no_workspace_source_file_exceeds_1500_lines() {
        const MAX_LINES: usize = 1_500;
        let crates_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap();
        let mut src_dirs = Vec::new();
        collect_crate_src_dirs(crates_dir, &mut src_dirs);
        src_dirs.sort();
        assert!(
            src_dirs.len() >= 27,
            "expected at least 27 workspace crate src/ directories under {}, found {}",
            crates_dir.display(),
            src_dirs.len()
        );
        let mut offenders = Vec::new();
        for src_dir in src_dirs {
            let rel_crate = src_dir.strip_prefix(crates_dir).unwrap();
            let mut files = Vec::new();
            collect_rs_files(&src_dir, &mut files);
            files.sort();
            assert!(!files.is_empty(), "{} has no .rs files", rel_crate.display());
            for file in files {
                let rel = file.strip_prefix(&src_dir).unwrap();
                let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let is_test = name == "tests.rs"
                    || name.ends_with("_tests.rs")
                    || rel
                        .components()
                        .any(|c| c.as_os_str() == std::ffi::OsStr::new("tests"));
                if is_test {
                    continue;
                }
                let lines = std::fs::read_to_string(&file).unwrap().lines().count();
                if lines > MAX_LINES {
                    offenders.push(format!(
                        "{}/{}: {lines} lines",
                        rel_crate.display(),
                        rel.display()
                    ));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "non-test source files exceeding {MAX_LINES} lines:\n{}",
            offenders.join("\n")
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

    /// SOLID plug-and-play feature isolation guard: standalone feature domain crates must never
    /// depend on `clarp-host` or `axum` in their `Cargo.toml` (and pure sync feature crates must
    /// also never pull in `tokio`), keeping domain tests isolated and compile times fast.
    #[test]
    fn standalone_feature_crates_never_depend_on_host_or_axum() {
        const STANDALONE_FEATURES: &[&str] = &[
            "clarp-stories",
            "clarp-janitors",
            "clarp-oracle",
            "clarp-calls",
            "clarp-meetings",
            "clarp-artifacts",
            "clarp-dashboards",
            "clarp-intentions",
            "clarp-teams",
        ];
        const ZERO_TOKIO_FEATURES: &[&str] = &[
            "clarp-stories",
            "clarp-janitors",
            "clarp-oracle",
            "clarp-calls",
            "clarp-meetings",
            "clarp-artifacts",
            "clarp-dashboards",
            "clarp-intentions",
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
            for dep in &deps {
                if FORBIDDEN.contains(&dep.as_str()) {
                    violations.push(format!(
                        "{crate_name}/Cargo.toml depends on forbidden crate `{dep}`"
                    ));
                }
                if ZERO_TOKIO_FEATURES.contains(crate_name) && dep == "tokio" {
                    violations.push(format!(
                        "{crate_name}/Cargo.toml depends on `tokio` (must remain sync and runtime-free)"
                    ));
                }
            }
        }
        assert!(
            violations.is_empty(),
            "standalone feature isolation boundary violated:\n{}",
            violations.join("\n")
        );
    }
}
