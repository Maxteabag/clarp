//! Pure bound-privacy domain: reader access policy, route classification table,
//! JSON/SSE redaction engine, owner-approval cards, and wire/config types.
//!
//! Zero `clarp-host`, `axum`, or `tokio` dependencies so privacy policy and redaction
//! tests compile and run in milliseconds.

pub mod access;
pub mod policy;
pub mod redact;
pub mod routes;

pub use access::{
    AgentPrivacy, AsAgentPrivacy, OWNER_ONLY_MESSAGE, REFUSED, Reader, TOOL_REFUSED,
    UNPLACED_UPDATE, may_read, read_with, reads_about, refusal_words, withheld_message,
    withheld_update,
};
pub use policy::{
    ASKED, Asked, Binding, Change, ReadersChange, apply_reader_list, binding_card, must_ask,
    reader_card,
};
pub use redact::{CARRIED, NAME_KEYS, WHOSE, Withheld, is_token, kept_key};
pub use routes::{
    About, CLASSES, Class, Names, class_of, effective_class, evaluate_named, path_segments,
    percent_decode_segment,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
