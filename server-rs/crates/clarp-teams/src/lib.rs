//! Teams of agents, as the Host keeps them.
//!
//! This crate is the domain of the Host's Teams feature and knows nothing of the Host: no
//! router, no fleet, no turns. It owns
//!
//! - [`desk`]: the [`Desk`], the durable team directory with its messages and per-recipient
//!   inboxes over one key-value store (`teams.db`), and its transport-free [`Error`];
//! - [`leader_memory`]: a team leader's decision memory (`clarp-admin leader-decision`), kept
//!   in the same store.
//!
//! The rules of a team (who leads, what a change may do, how a reply fans out) are the
//! kernel's (`clarp_kernel::teams`). The Host mounts the routes, opens `teams.db`, runs the
//! leader checks and answers the command in its `features::teams` module, the one place that
//! joins this crate to the Host.

pub mod desk;
mod id;
pub mod leader_memory;

pub use desk::{Deliveries, Desk, Error};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
