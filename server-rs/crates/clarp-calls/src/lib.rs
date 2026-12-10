//! Pure Calls domain without HTTP, Axum, Tokio, or Host runtime dependencies.
//!
//! Owns call and ring request validation, caller authorization policies, ring
//! availability and recents state machines, live-voice base64 PCM framing,
//! live-tool delegation receipt classification, and `clarp-admin call` CLI
//! argument validation.

pub mod audio;
pub mod cli;
pub mod policy;
pub mod state;
pub mod tools;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

/// Exact hub event names owned by the Calls feature.
pub const EVENT_EXACT: &[&str] = &["agent-ring", "group-call"];

/// Hub event prefixes owned by the Calls feature.
pub const EVENT_PREFIXES: &[&str] = &["agent_live.", "call-", "call_"];
