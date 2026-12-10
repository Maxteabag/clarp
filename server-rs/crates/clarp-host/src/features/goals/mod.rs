//! The Goals feature: the workers that keep durable goals moving.
//!
//! An agent's goals and plans are part of every agent (`/agent-goal`, `clarp-goal`, the plans
//! routes) and stay in the core. What this feature adds, registered only when the `goals`
//! module is enabled, are the two workers that act on them by themselves:
//!
//! - `goal_listener`: wakes an owner whose delegated work changed;
//! - `keeper`: keeps the open goals current beside their owners, where a keeper is on.
//!
//! When it is off neither worker starts.

use std::sync::Arc;

use super::{EventKinds, FeatureBuild, FeatureContext, PodHostFeature};
use crate::modules::Module;

/// The `FEATURES` entries this feature owns. None: goals themselves are the core's.
pub const CAPABILITIES: &[&str] = &[];

/// The hub events that belong to Goals.
pub const EVENT_KINDS: EventKinds = EventKinds {
    exact: clarp_goals_domain::events::GOAL_EVENT_EXACT,
    prefixes: clarp_goals_domain::events::GOAL_EVENT_PREFIXES,
    roster_prefixes: &[],
    artifact_types: &[],
};

/// Builds the feature; the registry calls it only when the `goals` module is enabled.
pub fn build(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    Ok(Arc::new(Goals))
}

struct Goals;

impl PodHostFeature for Goals {
    fn id(&self) -> &'static str {
        Module::Goals.key()
    }

    fn capabilities(&self) -> &'static [&'static str] {
        CAPABILITIES
    }

    fn event_kinds(&self) -> &'static EventKinds {
        &EVENT_KINDS
    }

    fn start_workers(&self, ctx: &FeatureContext<'_>) {
        crate::goal_listener::run(ctx.app);
        // And the open goals are kept current beside their owners, where a keeper is on.
        crate::keeper::run(ctx.app);
    }
}
