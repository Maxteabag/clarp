//! The Stories feature: `clarp-story`, the agent tool that publishes visual-first Stories.
//!
//! A story is an artifact of `type: "story"`, kept and served by the Host's library like any
//! other artifact; what this feature adds is the tool that makes one (`tool`), and the claim
//! on the hub events and artifact updates of stories. It is registered only when the
//! `stories` module is enabled; when it is off, `clarp-story` is answered as a tool this Host
//! does not have, and story events are left out of `/events`.

mod tool;

use std::sync::Arc;

use futures_util::future::BoxFuture;

use super::{EventKinds, FeatureBuild, PodHostFeature};
use crate::edge::App;
use crate::modules::Module;
use crate::tools::{ToolAnswer, ToolCall};

/// The `FEATURES` entries this feature owns. None: clients find Stories by the `stories` key
/// of the `modules` manifest.
pub const CAPABILITIES: &[&str] = &[];

/// The hub events that belong to Stories.
pub const EVENT_KINDS: EventKinds = EventKinds {
    exact: &[],
    prefixes: &["story-", "stories-", "story_"],
    roster_prefixes: &["story-", "stories-"],
    artifact_types: &["story"],
};

/// The agent tool this feature answers (primary `pod-story`; `clarp-story` is accepted as an alias).
pub const TOOL: &str = "pod-story";

/// Builds the feature; the registry calls it only when the `stories` module is enabled.
pub fn build(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    Ok(Arc::new(Stories))
}

struct Stories;

impl PodHostFeature for Stories {
    fn id(&self) -> &'static str {
        Module::Stories.key()
    }

    fn capabilities(&self) -> &'static [&'static str] {
        CAPABILITIES
    }

    fn event_kinds(&self) -> &'static EventKinds {
        &EVENT_KINDS
    }

    fn agent_tool(&self) -> Option<&'static str> {
        Some(TOOL)
    }

    fn run_agent_tool<'a>(&'a self, app: &'a App, call: &'a ToolCall) -> BoxFuture<'a, ToolAnswer> {
        Box::pin(tool::run(app, call))
    }
}
