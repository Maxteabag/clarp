//! Custom owner dashboards, as the Host keeps them on disk.
//!
//! Dashboards live under `<data_dir>/dashboards/` and can be set up in three drop-in forms:
//! 1. `<id>.html` — a single-file HTML dashboard.
//! 2. `<id>.json` — a dynamic native dashboard spec (or manifest).
//! 3. `<id>/` — a directory with `dashboard.json` and/or `index.html` plus static assets,
//!    optional live `command` generator (stdout JSON for `native`, stdout HTML for `html`),
//!    and optional `action_command` for interactive button/widget actions.
//!
//! This crate is the domain of the Host's Dashboards feature and knows nothing of the Host: no
//! router, no process runner, no clock. It owns
//!
//! - [`model`]: the manifest, where a dashboard was found, and the requests that change one;
//! - [`discover`]: finding every dashboard under a root, ids, titles, kinds and icons;
//! - [`store`]: writing and deleting a dashboard, and resolving one of its assets safely;
//! - [`payload`]: the JSON answered for a list, one dashboard and an action.
//!
//! The Host mounts the routes and runs a dashboard's commands in its `features::dashboards`
//! module, the one place that joins this crate to the Host.

pub mod discover;
pub mod error;
pub mod model;
pub mod payload;
pub mod store;

pub use discover::{discover_all, find_one, valid_id};
pub use error::{Error, ErrorKind};
pub use model::{ActionRequest, Dashboard, Manifest, Source, UpsertRequest};

/// How long a dashboard's `command` or `action_command` may run, in seconds.
pub const COMMAND_TIMEOUT_SECS: u64 = 15;
/// How much of a command's stdout is kept.
pub const MAX_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
/// How much of a command's stderr is kept.
pub const MAX_STDERR_BYTES: usize = 64 * 1024;
/// The largest asset served from a directory dashboard.
pub const MAX_ASSET_BYTES: usize = 10 * 1024 * 1024;

/// The refusal of a dashboard id that is not one.
pub const INVALID_ID: &str =
    "invalid dashboard id (use lowercase letters, digits, hyphens, underscores)";

/// A requested id, trimmed and lower-cased, when it is a valid one.
pub fn requested_id(raw: &str, refusal: &str) -> Result<String, Error> {
    let id = raw.trim().to_ascii_lowercase();
    if valid_id(&id) {
        Ok(id)
    } else {
        Err(Error::bad(refusal))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
