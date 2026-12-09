//! Tracked intentions: what a person asked agents to do, kept with an accountability lifecycle.
//!
//! This crate is the domain of the Host's Intentions feature and knows nothing of the Host:
//! no router, no fleet, no clock. It owns
//!
//! - [`model`]: the tracked record, its view, the summary and the requests that change them;
//! - [`text`]: whether a message asks for work (`qualifies_as_intention`, `is_trivial_prompt`),
//!   with inline upload paths stripped and a title derived from the words;
//! - [`record`]: evidence, prompt entries, migration of old records, imports of seed files;
//! - [`store`]: `<root>/items.json`, read and written atomically under one process-wide lock,
//!   and the capture of committed human messages into it;
//! - [`ops`]: upsert (evidence-gated `done`), merge, promote and delete;
//! - [`payload`]: the list answered for `GET /intentions`, joining the tracked records with the
//!   live goals and members the Host describes in [`payload::LiveMemberMeta`] and
//!   [`ops::LiveGoalInfo`].
//!
//! The Host mounts the routes, runs the observer and answers `clarp-admin intention` in its
//! `features::intentions` module, the one place that joins this crate to the Host.

pub mod error;
mod id;
pub mod model;
pub mod ops;
pub mod payload;
pub mod record;
pub mod store;
pub mod text;

pub use error::{Error, ErrorKind};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
