//! The Intentions feature: first-class saved user intentions with an accountability lifecycle
//! and live enrichment, the first [`PodHostFeature`].
//!
//! The domain (records, the store under `<data_dir>/intentions/items.json`, the reading of
//! messages, upsert/merge/promote/delete and the payload) is the `clarp-intentions` crate. This
//! module joins it to the Host and is registered only when the `intentions` module is enabled:
//!
//! - `routes`: the `/intentions*` routes;
//! - `observer`: the opt-in auto-capture (`intentions.auto_capture`, off by default), fed by
//!   the Host's events through [`PodHostFeature::on_event`];
//! - `cli`: the `clarp-admin intention ...` command;
//! - `live`: the fleet's members and live goals, joined into `GET /intentions`.
//!
//! Live Host Goals/Plans enrich a tracked intention when explicitly linked via
//! `linked_plan_id`. Unlinked live goals/plans are never mixed into `items`: they are surfaced
//! separately under `uncaptured_activity` (`source = "projected"`) and can be promoted into
//! saved tracked intentions via `POST /intentions/promote`.

mod cli;
mod live;
mod observer;
pub(super) mod routes;

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::http::StatusCode;
use clarp_intentions::{Error, ErrorKind};
use futures_util::future::BoxFuture;

use super::{EventKinds, FeatureBuild, FeatureContext, HostEvent, PodHostFeature};
use crate::edge::{ApiError, App};
use crate::modules::Module;
use crate::tools::{ToolAnswer, ToolCall};

/// The `FEATURES` entries this feature owns. None yet: clients find Intentions by the
/// `intentions` key of the `modules` manifest.
pub const CAPABILITIES: &[&str] = &[];

/// The hub events that belong to Intentions.
pub const EVENT_KINDS: EventKinds = EventKinds {
    exact: &[],
    prefixes: &["intention-", "intentions-", "intention_"],
    roster_prefixes: &["intention-", "intentions-"],
    artifact_types: &[],
};

/// Builds the feature; the registry calls it only when the `intentions` module is enabled.
pub fn build(build: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    Ok(Arc::new(Intentions {
        auto_capture: build.config.intentions_auto_capture,
        observer: OnceLock::new(),
    }))
}

struct Intentions {
    /// `intentions.auto_capture`: whether the observer runs at all.
    auto_capture: bool,
    /// The running observer's inbox, once its worker started.
    observer: OnceLock<observer::Inbox>,
}

impl PodHostFeature for Intentions {
    fn id(&self) -> &'static str {
        Module::Intentions.key()
    }

    fn capabilities(&self) -> &'static [&'static str] {
        CAPABILITIES
    }

    fn event_kinds(&self) -> &'static EventKinds {
        &EVENT_KINDS
    }

    fn routes(&self) -> Router<App> {
        routes::routes()
    }

    fn start_workers(&self, ctx: &FeatureContext<'_>) {
        if self.auto_capture {
            self.observer.get_or_init(|| observer::start(ctx.app));
        }
    }

    fn listens(&self) -> bool {
        self.observer.get().is_some()
    }

    fn on_event(&self, event: &HostEvent) {
        if let Some(inbox) = self.observer.get() {
            inbox.note(event);
        }
    }

    fn admin_command(&self) -> Option<&'static str> {
        Some("intention")
    }

    fn run_admin_command<'a>(
        &'a self,
        app: &'a App,
        call: &'a ToolCall,
        args: &'a [String],
    ) -> BoxFuture<'a, ToolAnswer> {
        Box::pin(cli::run(app, call, args))
    }
}

/// Where this Host keeps its tracked intentions.
fn root(app: &App) -> PathBuf {
    app.config.data_dir.join("intentions")
}

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        let status = match error.kind() {
            ErrorKind::BadRequest => StatusCode::BAD_REQUEST,
            ErrorKind::NotFound => StatusCode::NOT_FOUND,
            ErrorKind::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        };
        match error.body() {
            Some(body) => ApiError::custom(status, error.message(), body.clone()),
            None => ApiError::new(status, error.message()),
        }
    }
}
