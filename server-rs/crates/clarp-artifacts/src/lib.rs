//! Pure Artifacts domain without HTTP, Axum, Tokio, or Host runtime dependencies.
//!
//! Owns artifact/html-form/report/decision/render-spec domain constants and field typing,
//! declarative custom user-defined artifact type specs (`custom_types`), HTTPS origin
//! allowlist normalization and validation, immutable report revision checks, list projection
//! and slimming serializers, and `clarp-agent-artifacts` CLI parsing.

pub mod cli;
pub mod custom_types;
pub mod model;
pub mod origins;
pub mod projection;
pub mod revisions;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
