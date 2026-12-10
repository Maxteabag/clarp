//! The Voice feature: an agent's spoken answers and the voices they are spoken in.
//!
//! The speaking and hearing themselves (`voice`, `heard`) and their routes are part of every
//! Host, as calls and meetings speak with them too. What this feature adds, registered only
//! when the `voice` module is enabled, is the speech the Host keeps ready for it (the shared
//! parts in `speech.rs`: the listen-first generation, the voices' names, the staging sweep)
//! and its events, which `/events` leaves out while it is off.

use std::sync::Arc;

use super::{EventKinds, FeatureBuild, PodHostFeature};
use crate::modules::Module;

/// The `FEATURES` entries this feature owns. None yet: its routes are still the core's.
pub const CAPABILITIES: &[&str] = &[];

/// The hub events that belong to Voice.
pub const EVENT_KINDS: EventKinds = EventKinds {
    exact: clarp_voice::herald::VOICE_EVENT_EXACT,
    prefixes: &[],
    roster_prefixes: clarp_voice::herald::VOICE_EVENT_ROSTER_PREFIXES,
    artifact_types: &[],
};

/// Builds the feature; the registry calls it only when the `voice` module is enabled.
pub fn build(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    Ok(Arc::new(Voice))
}

struct Voice;

impl PodHostFeature for Voice {
    fn id(&self) -> &'static str {
        Module::Voice.key()
    }

    fn capabilities(&self) -> &'static [&'static str] {
        CAPABILITIES
    }

    fn event_kinds(&self) -> &'static EventKinds {
        &EVENT_KINDS
    }
}
