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
//! - the start calls [`HostFeatureRegistry::start_workers`], so a disabled feature spawns nothing;
//! - hub events reach [`PodHostFeature::on_event`] through one dispatcher task, spawned only when
//!   a registered feature listens;
//! - `clarp-admin <command>` is offered to the feature that claims the command;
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

pub mod intentions;

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use axum::Router;
use futures_util::future::BoxFuture;
use tokio::sync::broadcast;

use crate::config::Config;
use crate::edge::App;
use crate::hub::Published;
use crate::modules::Module;
use crate::tools::{ToolAnswer, ToolCall};

/// What a running feature is handed when the Host starts its workers.
pub struct FeatureContext<'a> {
    pub app: &'a App,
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

    /// The feature's routes, merged into the Host's router inside every guard of the core.
    fn routes(&self) -> Router<App> {
        Router::new()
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
}

/// One feature this build can run: what the registry knows of it without building it.
pub struct FeatureEntry {
    /// The `[modules]` module the feature is.
    pub module: Module,
    /// The `FEATURES` entries it owns, withheld from `GET /server-info` while it is off. The
    /// same list its [`PodHostFeature::capabilities`] answers.
    pub capabilities: &'static [&'static str],
    /// Builds the feature; called only when its module is enabled.
    pub build: fn(&Config) -> Arc<dyn PodHostFeature>,
}

/// Every optional Host feature: the one composition root. Adding a feature is one entry here
/// and its module of this folder; nothing else in the core names it.
pub const CATALOG: &[FeatureEntry] = &[FeatureEntry {
    module: Module::Intentions,
    capabilities: intentions::CAPABILITIES,
    build: intentions::build,
}];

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
    /// Builds the enabled features of `config.modules` from [`CATALOG`].
    pub fn compose(config: &Config) -> Self {
        Self::compose_from(CATALOG, config)
    }

    fn compose_from(catalog: &[FeatureEntry], config: &Config) -> Self {
        let mut registry = Self::default();
        for module in Module::ALL {
            let enabled = config.modules.is_enabled(module);
            match catalog.iter().find(|entry| entry.module == module) {
                Some(entry) if enabled => registry.features.push((entry.build)(config)),
                Some(entry) => registry.withheld.extend(entry.capabilities.iter().copied()),
                None if enabled => {
                    registry.legacy.insert(module);
                }
                None => {}
            }
        }
        registry
    }

    /// The registered features, in the order of `Module::ALL`.
    pub fn features(&self) -> impl Iterator<Item = &Arc<dyn PodHostFeature>> {
        self.features.iter()
    }

    /// Whether a feature with this module key is registered.
    pub fn has(&self, id: &str) -> bool {
        self.features.iter().any(|feature| feature.id() == id)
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

    use super::*;
    use crate::modules::{ModulesConfig, Preset};

    fn config_with(modules: ModulesConfig) -> Config {
        let dir = std::env::temp_dir().join(format!("clarp-features-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let at = dir.to_str().unwrap();
        let args = ["--data", at, "--run", at, "--cwd", at, "--config", at].map(String::from);
        let mut config = Config::from_args(args.into_iter()).unwrap();
        config.modules = modules;
        config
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

    fn build_probe(_: &Config) -> Arc<dyn PodHostFeature> {
        BUILT.fetch_add(1, Ordering::SeqCst);
        Arc::new(Probe)
    }

    const PROBE_CATALOG: &[FeatureEntry] = &[FeatureEntry {
        module: Module::Teams,
        capabilities: &["teams"],
        build: build_probe,
    }];

    #[test]
    fn every_catalog_entry_builds_the_feature_it_describes() {
        let config = config_with(ModulesConfig::full());
        for entry in CATALOG {
            let feature = (entry.build)(&config);
            assert_eq!(feature.id(), entry.module.key());
            assert_eq!(feature.is_core(), entry.module.is_core());
            assert_eq!(feature.capabilities(), entry.capabilities);
        }
    }

    #[test]
    fn full_profile_registers_intentions_and_publishes_the_same_manifest_as_modules() {
        let config = config_with(ModulesConfig::full());
        let registry = HostFeatureRegistry::compose(&config);
        assert!(registry.has("intentions"));
        assert_eq!(registry.manifest(), config.modules.manifest());
        assert!(registry.admin_command("intention").is_some());
    }

    #[test]
    fn disabled_intentions_is_never_registered_and_leaves_the_manifest() {
        let mut modules = ModulesConfig::full();
        modules.apply_overrides(&[], &["intentions".to_string()]);
        let config = config_with(modules);
        let registry = HostFeatureRegistry::compose(&config);
        assert!(!registry.has("intentions"));
        assert_eq!(registry.features().count(), 0);
        assert!(!registry.manifest().contains(&"intentions".to_string()));
        assert_eq!(registry.manifest(), config.modules.manifest());
        assert!(registry.admin_command("intention").is_none());
    }

    #[test]
    fn every_preset_publishes_the_manifest_of_its_modules() {
        for preset in [Preset::Minimal, Preset::Standard, Preset::Full] {
            let config = config_with(ModulesConfig::from_preset(preset));
            let registry = HostFeatureRegistry::compose(&config);
            assert_eq!(registry.manifest(), config.modules.manifest(), "{preset:?}");
        }
    }

    #[test]
    fn a_disabled_feature_is_not_built_and_its_capabilities_are_withheld() {
        let before = BUILT.load(Ordering::SeqCst);
        let off = config_with(ModulesConfig::from_preset(Preset::Standard));
        let registry = HostFeatureRegistry::compose_from(PROBE_CATALOG, &off);
        assert_eq!(
            BUILT.load(Ordering::SeqCst),
            before,
            "a disabled feature was built"
        );
        assert!(!registry.has("teams"));
        assert!(!registry.advertises("teams"));
        assert!(registry.advertises("module_manifest"));
        assert!(!registry.manifest().contains(&"teams".to_string()));

        let on = config_with(ModulesConfig::full());
        let registry = HostFeatureRegistry::compose_from(PROBE_CATALOG, &on);
        assert_eq!(BUILT.load(Ordering::SeqCst), before + 1);
        assert!(registry.has("teams"));
        assert!(registry.advertises("teams"));
        assert!(registry.manifest().contains(&"teams".to_string()));
    }
}
