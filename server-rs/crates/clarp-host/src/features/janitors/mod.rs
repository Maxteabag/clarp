//! The Janitors feature: the Host's own janitor agents, their routes and their runner.
//!
//! Janitors (their book, runs, triggers and policy) are `crate::janitors`. This module mounts
//! them and is registered only when the `janitors` module is enabled:
//!
//! - `at_start` installs the janitors a Host has of its own, each once, paused, before the start
//!   waits for every agent's row: with these, every agent the start admits is in the roster;
//! - `routes`: `/janitors*`, `/janitor-policy`, `/janitor-triggers*`, `/janitor-runs/*`;
//! - `start_workers`: the runner that runs a janitor's scheduled task when its schedule says.
//!
//! When it is off nothing is installed or run, those paths answer the Host's 404, and the
//! `janitor_*` entries of `FEATURES` are not advertised.

use std::sync::Arc;

use axum::Router;
use futures_util::future::BoxFuture;

use super::{EventKinds, FeatureBuild, FeatureContext, PodHostFeature};
use crate::edge::App;
use crate::modules::Module;

/// The `FEATURES` entries this feature owns, advertised only while its routes are there.
pub const CAPABILITIES: &[&str] = &["janitor_scheduled_tasks", "janitor_adaptive_intervals"];

/// The hub events that belong to Janitors.
pub const EVENT_KINDS: EventKinds = EventKinds {
    exact: &[],
    prefixes: &["janitor-", "janitors-", "janitor_"],
    roster_prefixes: &["janitor-"],
    artifact_types: &[],
};

/// Builds the feature; the registry calls it only when the `janitors` module is enabled.
pub fn build(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    Ok(Arc::new(Janitors))
}

struct Janitors;

impl PodHostFeature for Janitors {
    fn id(&self) -> &'static str {
        Module::Janitors.key()
    }

    fn capabilities(&self) -> &'static [&'static str] {
        CAPABILITIES
    }

    fn event_kinds(&self) -> &'static EventKinds {
        &EVENT_KINDS
    }

    fn routes(&self) -> Router<App> {
        crate::janitors::routes()
    }

    fn at_start<'a>(&'a self, ctx: &'a FeatureContext<'a>) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Err(why) = crate::janitors::install(ctx.app).await {
                eprintln!("clarp-host: its own janitors were not installed: {}", why.0);
            }
        })
    }

    fn start_workers(&self, ctx: &FeatureContext<'_>) {
        crate::janitors::run(ctx.app);
    }
}
