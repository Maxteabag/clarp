//! Optional Host features, composed once at boot (`PodHostFeature`, `HostFeatureRegistry`).
//!
//! Static feature metadata, hub event ownership policies, and pure registry resolution live in
//! the Host-independent [`clarp_feature_sdk`] crate. An optional product module of the Host (one
//! of the `[modules]` keys of `modules.rs`) that has been made a feature implements
//! [`PodHostFeature`] and has one entry in [`CATALOG`], the single composition root. At boot
//! [`HostFeatureRegistry::compose`] reads the resolved `[modules]` once and builds the features
//! whose module is enabled. From then on the core asks the registry, never a module's name:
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
//! static [`FeatureDescriptor`] the registry needs about it while it is off, and nothing else.
//!
//! Every optional product module (all 14 non-baseline modules of `modules.rs`) is in [`CATALOG`].
//! The 5 baseline modules (`Module::STANDARD`: `chats`, `core`, `settings`, `updates`,
//! `notifications`) stay wired by the core and are carried in `HostFeatureRegistry.spec` when
//! enabled; there is no legacy fallback.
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
use std::sync::Arc;

use axum::Router;
pub use clarp_feature_sdk::{
    EventKinds, EventPrefixPolicy, FeatureDescriptor, FeatureManifestEntry, RegistrySpec,
};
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

/// The catalogued feature that owns a hub event, whether or not it is registered: the hub
/// tags the event with it when it is published, and `/events` filters by that tag. `None` for
/// a core event that no catalogued feature declares.
pub fn event_module(event: &Value) -> Option<Module> {
    let kind = event["type"].as_str().unwrap_or("");
    let roster_kind = event["kind"].as_str();
    let artifact_type = event["artifact_type"]
        .as_str()
        .or_else(|| event["kind"].as_str());
    clarp_feature_sdk::classify_event(&CATALOG_DESCRIPTORS, kind, roster_kind, artifact_type)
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

/// One feature this build can run: its static Host-independent [`FeatureDescriptor`] plus its
/// Host shared parts and builder function.
pub struct FeatureEntry {
    /// Static Host-independent contract descriptor (`clarp-feature-sdk`).
    pub descriptor: FeatureDescriptor,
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
        descriptor: FeatureDescriptor {
            module: Module::Calls,
            capabilities: calls::CAPABILITIES,
            event_kinds: &calls::EVENT_KINDS,
            shared_parts: &[speech::GENERATION_KEY, speech::SPEECH_KEY],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[&speech::GENERATION, &speech::SPEECH],
        build: calls::build,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::CarMode,
            capabilities: events_only::CAPABILITIES,
            event_kinds: &events_only::CAR_MODE_EVENTS,
            shared_parts: &[],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[],
        build: events_only::build_car_mode,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Dashboards,
            capabilities: dashboards::CAPABILITIES,
            event_kinds: &dashboards::EVENT_KINDS,
            shared_parts: &[],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[],
        build: dashboards::build,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Flic,
            capabilities: events_only::CAPABILITIES,
            event_kinds: &events_only::FLIC_EVENTS,
            shared_parts: &[],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[],
        build: events_only::build_flic,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Goals,
            capabilities: goals::CAPABILITIES,
            event_kinds: &goals::EVENT_KINDS,
            shared_parts: &[],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[],
        build: goals::build,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Intentions,
            capabilities: intentions::CAPABILITIES,
            event_kinds: &intentions::EVENT_KINDS,
            shared_parts: &[],
            admin_command: Some("intention"),
            agent_tool: None,
        },
        shared: &[],
        build: intentions::build,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Janitors,
            capabilities: janitors::CAPABILITIES,
            event_kinds: &janitors::EVENT_KINDS,
            shared_parts: &[],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[],
        build: janitors::build,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Meetings,
            capabilities: meetings::CAPABILITIES,
            event_kinds: &meetings::EVENT_KINDS,
            shared_parts: &[speech::SPEECH_KEY],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[&speech::SPEECH],
        build: meetings::build,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Oracle,
            capabilities: oracle::CAPABILITIES,
            event_kinds: &oracle::EVENT_KINDS,
            shared_parts: &[],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[],
        build: oracle::build,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Podcasts,
            capabilities: events_only::CAPABILITIES,
            event_kinds: &events_only::PODCASTS_EVENTS,
            shared_parts: &[],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[],
        build: events_only::build_podcasts,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Stories,
            capabilities: stories::CAPABILITIES,
            event_kinds: &stories::EVENT_KINDS,
            shared_parts: &[],
            admin_command: None,
            agent_tool: Some(stories::TOOL),
        },
        shared: &[],
        build: stories::build,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Teams,
            capabilities: teams::CAPABILITIES,
            event_kinds: &teams::EVENT_KINDS,
            shared_parts: &[],
            admin_command: Some("leader-decision"),
            agent_tool: None,
        },
        shared: &[],
        build: teams::build,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Voice,
            capabilities: voice::CAPABILITIES,
            event_kinds: &voice::EVENT_KINDS,
            shared_parts: &[speech::GENERATION_KEY, speech::SPEECH_KEY],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[&speech::GENERATION, &speech::SPEECH],
        build: voice::build,
    },
    FeatureEntry {
        descriptor: FeatureDescriptor {
            module: Module::Watch,
            capabilities: events_only::CAPABILITIES,
            event_kinds: &events_only::WATCH_EVENTS,
            shared_parts: &[],
            admin_command: None,
            agent_tool: None,
        },
        shared: &[],
        build: events_only::build_watch,
    },
];

/// Compile-time slice of [`FeatureDescriptor`]s projected directly from [`CATALOG`].
pub const CATALOG_DESCRIPTORS: [FeatureDescriptor; CATALOG.len()] = {
    let mut out = [CATALOG[0].descriptor; CATALOG.len()];
    let mut i = 0;
    while i < CATALOG.len() {
        out[i] = CATALOG[i].descriptor;
        i += 1;
    }
    out
};

/// The features this Host runs, decided once at boot from its `[modules]`.
#[derive(Default)]
pub struct HostFeatureRegistry {
    features: Vec<Arc<dyn PodHostFeature>>,
    /// The parts the registered features share, each once, in the order first declared.
    shared: Vec<&'static dyn SharedPart>,
    /// Host-independent resolution of enabled/baseline modules, withheld capabilities, and
    /// structured manifest entries from `clarp-feature-sdk`.
    spec: RegistrySpec,
}

impl HostFeatureRegistry {
    /// Builds the enabled features of `build.config.modules` from [`CATALOG`].
    pub fn compose(build: &FeatureBuild<'_>) -> Result<Self, String> {
        Self::compose_from(CATALOG, build)
    }

    fn compose_from(catalog: &[FeatureEntry], build: &FeatureBuild<'_>) -> Result<Self, String> {
        let descriptors: Vec<FeatureDescriptor> =
            catalog.iter().map(|entry| entry.descriptor).collect();
        let spec = RegistrySpec::resolve(&descriptors, |module| {
            build.config.modules.is_enabled(module)
        });
        let shared = shared_parts(catalog, build.config);
        for part in &shared {
            part.prepare(build);
        }
        let mut features = Vec::with_capacity(spec.enabled_modules.len());
        for &module in &spec.enabled_modules {
            if let Some(entry) = catalog.iter().find(|entry| entry.descriptor.module == module) {
                features.push((entry.build)(build)?);
            }
        }
        Ok(Self {
            features,
            shared,
            spec,
        })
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

    /// Structured feature manifest entries resolved by `clarp-feature-sdk`.
    pub fn manifest_entries(&self) -> &[FeatureManifestEntry] {
        &self.spec.entries
    }

    /// Typed wire manifest for `GET /server-info`'s `modules`: the enabled baseline modules and
    /// every registered optional feature.
    pub fn modules_manifest(&self) -> ModulesManifest {
        self.spec.modules_manifest()
    }

    /// Sorted module keys for `GET /server-info`'s `modules`: the enabled baseline modules and
    /// every registered optional feature.
    pub fn manifest(&self) -> Vec<String> {
        self.spec.manifest_keys()
    }

    /// Whether `GET /server-info` may advertise this entry of `FEATURES`: not when a feature
    /// that is not registered owns it.
    pub fn advertises(&self, capability: &str) -> bool {
        self.spec.advertises(capability)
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

    /// The registered feature that answers the agent tool `tool` (accepting both primary `pod-*`
    /// and backwards-compatible `clarp-*` aliases).
    pub fn agent_tool(&self, tool: &str) -> Option<&Arc<dyn PodHostFeature>> {
        let alias = tool
            .strip_prefix("clarp-")
            .map(|rest| format!("pod-{rest}"))
            .or_else(|| tool.strip_prefix("pod-").map(|rest| format!("clarp-{rest}")));
        self.features.iter().find(|feature| {
            feature.agent_tool().is_some_and(|registered| {
                registered == tool || alias.as_deref() == Some(registered)
            })
        })
    }
}

/// The distinct shared parts of `catalog`'s features that `config` enables, in catalog order.
fn shared_parts(catalog: &[FeatureEntry], config: &Config) -> Vec<&'static dyn SharedPart> {
    let mut parts: Vec<&'static dyn SharedPart> = Vec::new();
    for entry in catalog {
        if !config.modules.is_enabled(entry.descriptor.module) {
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
    let spec = RegistrySpec::resolve(&CATALOG_DESCRIPTORS, |module| {
        config.modules.is_enabled(module)
    });
    spec.shares(key)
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
mod router_port_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod router_port_w6_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod router_port_w7_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod router_port_w8_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod router_port_w9_tests;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
