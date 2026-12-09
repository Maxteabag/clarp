//! Lightweight events-only Host features (`podcasts`, `car_mode`, `watch`, `flic`).
//!
//! Each owns no HTTP routes, background workers, or `FEATURES` capabilities yet, and declares the
//! hub event kinds `/events` filters when the module is disabled.

use std::sync::Arc;

use super::{EventKinds, FeatureBuild, PodHostFeature};
use crate::modules::Module;

/// None of these events-only features claims a `FEATURES` capability yet.
pub const CAPABILITIES: &[&str] = &[];

/// The hub events that belong to Podcasts.
pub const PODCASTS_EVENTS: EventKinds = EventKinds {
    exact: &[],
    prefixes: &["podcast-", "podcasts-", "podcast_"],
    roster_prefixes: &[],
    artifact_types: &["podcast"],
};

/// The hub events that belong to Car Mode.
pub const CAR_MODE_EVENTS: EventKinds = EventKinds {
    exact: &[],
    prefixes: &["car-mode-", "car_mode-", "car_mode_"],
    roster_prefixes: &[],
    artifact_types: &[],
};

/// The hub events that belong to Watch.
pub const WATCH_EVENTS: EventKinds = EventKinds {
    exact: &[],
    prefixes: &["watch-", "watch_"],
    roster_prefixes: &[],
    artifact_types: &[],
};

/// The hub events that belong to Flic.
pub const FLIC_EVENTS: EventKinds = EventKinds {
    exact: &[],
    prefixes: &["flic-", "flic_"],
    roster_prefixes: &[],
    artifact_types: &[],
};

struct EventsOnly {
    module: Module,
    event_kinds: &'static EventKinds,
}

impl PodHostFeature for EventsOnly {
    fn id(&self) -> &'static str {
        self.module.key()
    }

    fn capabilities(&self) -> &'static [&'static str] {
        CAPABILITIES
    }

    fn event_kinds(&self) -> &'static EventKinds {
        self.event_kinds
    }
}

fn build(
    module: Module,
    event_kinds: &'static EventKinds,
) -> Result<Arc<dyn PodHostFeature>, String> {
    Ok(Arc::new(EventsOnly {
        module,
        event_kinds,
    }))
}

pub fn build_podcasts(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    build(Module::Podcasts, &PODCASTS_EVENTS)
}

pub fn build_car_mode(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    build(Module::CarMode, &CAR_MODE_EVENTS)
}

pub fn build_watch(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    build(Module::Watch, &WATCH_EVENTS)
}

pub fn build_flic(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    build(Module::Flic, &FLIC_EVENTS)
}
