//! Pure Voice domain rules and policies without any Host, HTTP, or async runtime dependencies.
//!
//! Covers:
//! - [`catalog`]: built-in provider registry, key-name mapping, Cartesia voice row/name projection,
//!   host-side provider availability filtering, and speech environment-key bitmasking.
//! - [`profile`]: voice profile/settings validation (`POST /tts/providers`, `POST /agent-voice`),
//!   provider-refusal messaging, and Google error code extraction.
//! - [`preview`]: preview/narration prompt formatting, cache filename & ETag derivation, fallback
//!   eligibility, and lock-bucket hashing.
//! - [`herald`]: herald/outside-clip prefixes, audio cache-control policies, hub event constants
//!   and builders, opening-tag merging, and clip retention eviction policy.

pub mod catalog;
pub mod herald;
pub mod preview;
pub mod profile;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
