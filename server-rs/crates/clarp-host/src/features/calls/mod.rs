//! The Calls feature: what keeps a call alive across a restart, and the workers that move
//! calls along.
//!
//! The calls desk (`calls`, `App.calls`) and its routes are part of every Host. What this
//! feature adds, registered only when the `calls` module is enabled:
//!
//! - the gate through which an agent's turn asks for a call's opening to be launched, offered
//!   as a service (`calls::opening_launch::Gate`); while Calls is off the Host's agents are
//!   given a gate nobody listens to, and an ask through it is refused at once;
//! - at the start, the recovery of the calls that were bound when the Host stopped, before the
//!   Host tells that calls are recovered (a failure stops the start, as before);
//! - its workers: the rings that were due are looked at again, openings past their time are
//!   pruned every minute, and the opening requests are launched;
//! - the speech it needs (`speech::GENERATION`, `speech::SPEECH`);
//! - its events, which `/events` leaves out while it is off.

use std::sync::{Arc, Mutex, PoisonError};

use futures_util::future::BoxFuture;
use tokio::sync::mpsc;

use super::{EventKinds, FeatureBuild, FeatureContext, PodHostFeature};
use crate::calls::opening_launch::{self, Gate, Request};
use crate::modules::Module;

/// The `FEATURES` entries this feature owns. None yet: its routes are still the core's.
pub const CAPABILITIES: &[&str] = &[];

/// The hub events that belong to Calls.
pub const EVENT_KINDS: EventKinds = EventKinds {
    exact: &["agent-ring", "group-call"],
    prefixes: &["agent_live.", "call-", "call_"],
    roster_prefixes: &[],
    artifact_types: &[],
};

/// Builds the feature; the registry calls it only when the `calls` module is enabled.
pub fn build(_: &FeatureBuild<'_>) -> Result<Arc<dyn PodHostFeature>, String> {
    let (gate, requests) = opening_launch::channel();
    Ok(Arc::new(Calls {
        gate: Arc::new(gate),
        requests: Mutex::new(Some(requests)),
    }))
}

struct Calls {
    gate: Arc<Gate>,
    /// Taken by the worker that launches openings, once.
    requests: Mutex<Option<mpsc::UnboundedReceiver<Request>>>,
}

impl PodHostFeature for Calls {
    fn id(&self) -> &'static str {
        Module::Calls.key()
    }

    fn capabilities(&self) -> &'static [&'static str] {
        CAPABILITIES
    }

    fn event_kinds(&self) -> &'static EventKinds {
        &EVENT_KINDS
    }

    fn service(&self) -> Option<Arc<dyn std::any::Any + Send + Sync>> {
        Some(self.gate.clone())
    }

    fn recover<'a>(&'a self, ctx: &'a FeatureContext<'a>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let app = ctx.app;
            // A ring that rang when the Host stopped has its time again, or is missed now: the
            // apps and its agent are told without anybody having to ask first. What recovers,
            // later, the call of an agent that does not answer now.
            let recovering = crate::calls::opening::Recovering(app.clone());
            app.mouth.held.recovered_by(Arc::new(recovering));
            app.calls.recover_bindings(app).await.map_err(|e| e.0)
        })
    }

    fn start_workers(&self, ctx: &FeatureContext<'_>) {
        let app = ctx.app;
        crate::calls::resume(app);
        let pruning = app.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            loop {
                tick.tick().await;
                if let Err(why) = pruning.calls.prune_openings(&pruning).await {
                    eprintln!("clarp-host: opening retention: {}", why.0);
                }
            }
        });
        let requests = self
            .requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(requests) = requests {
            tokio::spawn(opening_launch::run(app.clone(), requests));
        }
    }
}
