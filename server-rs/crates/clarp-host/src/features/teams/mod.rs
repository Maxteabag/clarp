//! The Teams feature: the Host's durable team directory, messages and per-recipient inboxes,
//! and the idle leader checks.
//!
//! The desk and the leaders' decision memory are the `clarp-teams` crate; the rules of a team
//! are the kernel's (`clarp_kernel::teams`). This module joins them to the Host and is
//! registered only when the `teams` module is enabled:
//!
//! - `build` opens `<data_dir>/teams.db` and the [`Desk`] over it, offered to the rest of the
//!   Host as a service (`HostFeatureRegistry::service`): the turn boundary of every agent and
//!   the snapshot read it there;
//! - `routes`: `/teams*` and `/team-nudging`;
//! - `runtime`: the desk at the turn boundary ([`runtime::TurnTeams`]) and the idle leader
//!   checks started by `start_workers`;
//! - `leader_memory`: `clarp-admin leader-decision`.
//!
//! When it is off, `teams.db` is never created or opened, these paths answer the Host's 404,
//! `leader-decision` is an unknown command, and no leader check runs. The core reads an empty
//! [`Desk::disabled`] in its place.

mod leader_memory;
pub(super) mod routes;
pub mod runtime;

use std::any::Any;
use std::sync::Arc;

use axum::Router;
use clarp_teams::Desk;
use futures_util::future::BoxFuture;

use super::{EventKinds, FeatureBuild, FeatureContext, PodHostFeature};
use crate::edge::App;
use crate::modules::Module;
use crate::tools::{ToolAnswer, ToolCall};

/// The `FEATURES` entries this feature owns: `teams` is advertised only while the routes it
/// names are there.
pub const CAPABILITIES: &[&str] = &["teams"];

/// The hub events that belong to Teams.
pub const EVENT_KINDS: EventKinds = EventKinds {
    exact: &[],
    prefixes: &["team-", "teams-", "team_"],
    roster_prefixes: &["team-", "teams-"],
    artifact_types: &[],
};

/// Opens `teams.db` and builds the feature; the registry calls it only when the `teams` module
/// is enabled.
pub fn build(build: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    let disk = build
        .tables
        .open(&build.config.data_dir.join("teams.db"))
        .map_err(|error| error.to_string())?;
    let desk = Desk::open(disk).map_err(|error| error.to_string())?;
    Ok(Arc::new(Teams {
        desk: Arc::new(desk),
    }))
}

struct Teams {
    desk: Arc<Desk>,
}

impl PodHostFeature for Teams {
    fn id(&self) -> &'static str {
        Module::Teams.key()
    }

    fn capabilities(&self) -> &'static [&'static str] {
        CAPABILITIES
    }

    fn event_kinds(&self) -> &'static EventKinds {
        &EVENT_KINDS
    }

    fn service(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        Some(self.desk.clone())
    }

    fn routes(&self) -> Router<App> {
        routes::routes()
    }

    fn start_workers(&self, ctx: &FeatureContext<'_>) {
        runtime::run(ctx.app);
    }

    fn admin_command(&self) -> Option<&'static str> {
        Some("leader-decision")
    }

    fn run_admin_command<'a>(
        &'a self,
        app: &'a App,
        call: &'a ToolCall,
        args: &'a [String],
    ) -> BoxFuture<'a, ToolAnswer> {
        Box::pin(leader_memory::run(app, call, args))
    }
}
