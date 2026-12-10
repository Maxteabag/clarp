//! Host-independent SDK for plug-and-play Clarp features.
//!
//! This crate owns the pure data contracts and verification helpers shared between optional
//! feature crates and the Host composition root (`clarp-host`):
//!
//! - [`EventPrefixPolicy`] (aliased as [`EventKinds`]): declares the hub event types, prefixes,
//!   roster sub-kinds, and artifact sub-kinds owned by a feature, plus overlap detection and
//!   event classification.
//! - [`FeatureDescriptor`], [`FeatureManifestEntry`], and [`RegistrySpec`]: static metadata for
//!   each optional module, serializable manifest entries, and pure resolution of enabled modules,
//!   baseline modules, withheld capabilities, and deduplicated shared parts.
//! - [`FeatureBoundaryAudit`]: pure contract verification helpers covering catalog completeness,
//!   disjoint event ownership, unique capabilities/commands/tools, source line ceilings, router
//!   module-check bans, and standalone crate dependency isolation.
//!
//! By design this crate depends only on `clarp-protocol` and `serde`, with zero `clarp-host`,
//! `axum`, or `tokio` dependencies.

pub mod audit;
pub mod descriptor;
pub mod events;

pub use audit::{CatalogViolation, FeatureBoundaryAudit, SourceLineAuditReport};
pub use descriptor::{FeatureDescriptor, FeatureManifestEntry, RegistrySpec};
pub use events::{EventKinds, EventOverlap, EventPrefixPolicy, classify_event};

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
