//! The Meetings feature: several agents and the owner in one spoken conversation.
//!
//! Registered only when the `meetings` module is enabled. It keeps the Host's speech ready
//! (the shared part `speech::SPEECH`: the voices' names and the staging sweep) and owns the
//! meeting events, which `/events` leaves out while it is off.

use std::sync::Arc;

use super::{EventKinds, FeatureBuild, PodHostFeature};
use crate::modules::Module;

/// The `FEATURES` entries this feature owns. None yet: its routes are still the core's.
pub const CAPABILITIES: &[&str] = clarp_meetings::CAPABILITIES;

/// The hub events that belong to Meetings.
pub const EVENT_KINDS: EventKinds = EventKinds {
    exact: &[],
    prefixes: clarp_meetings::EVENT_PREFIXES,
    roster_prefixes: &[],
    artifact_types: &[],
};

/// Builds the feature; the registry calls it only when the `meetings` module is enabled.
pub fn build(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    Ok(Arc::new(Meetings))
}

struct Meetings;

impl PodHostFeature for Meetings {
    fn id(&self) -> &'static str {
        Module::Meetings.key()
    }

    fn capabilities(&self) -> &'static [&'static str] {
        CAPABILITIES
    }

    fn event_kinds(&self) -> &'static EventKinds {
        &EVENT_KINDS
    }
}
