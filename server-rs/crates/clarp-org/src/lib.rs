//! Pure organization policy, verification, governance, and Room safety domain.
//!
//! Contains zero HTTP server, HTTP client, or async runtime dependencies so org policy
//! verification, tool/domain enforcement, MCP config materialization, prompt shielding,
//! and egress DLP scrubbing can be compiled and unit-tested in isolation.

pub mod crypto;
pub mod model;
pub mod policy;
pub mod shield;

pub use crypto::{
    canonical_bundle_payload, decode_base64_flexible, encode_base64, sha256_hex,
    verify_bundle_signature, verify_bundle_skills,
};
pub use model::{
    BundleFetchOutcome, ModelProfile, OrgConfig, OrgError, OrgMcpServer, OrgRule, OrgSkill,
    PolicyBundle, RoutingPolicy,
};
pub use policy::{
    EffectivePolicy, ToolDecision, materialize_strict_mcp_config, write_strict_mcp_config_file,
};
pub use shield::{
    CapabilityProfile, EgressDlpResult, InboundRoomMessage, PromptShieldResult, TrustTier,
    apply_prompt_shield, format_attributed_turn, scrub_egress,
};

#[cfg(test)]
mod tests;
