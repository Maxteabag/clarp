//! Hub event ownership declarations and classification for optional Host features.

use std::fmt;

use clarp_protocol::modules::Module;

use crate::descriptor::FeatureDescriptor;

/// The hub events a feature owns, by their `type` (and, for the two core types that carry
/// several modules' changes, by their sub-kind).
///
/// `/events` filters these events out of streams that exclude the feature, or out of every stream
/// while the feature is disabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventPrefixPolicy {
    /// Whole `type`s.
    pub exact: &'static [&'static str],
    /// `type` prefixes.
    pub prefixes: &'static [&'static str],
    /// Prefixes of the `kind` of an `agent-roster` event.
    pub roster_prefixes: &'static [&'static str],
    /// `artifact_type` (or `kind`) values of an `artifact-updated` event.
    pub artifact_types: &'static [&'static str],
}

/// Alias kept for Host feature modules that declare `pub const EVENT_KINDS: EventKinds`.
pub type EventKinds = EventPrefixPolicy;

/// A concrete overlap between two features' [`EventPrefixPolicy`] declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOverlap {
    pub channel: &'static str,
    pub claimed: &'static str,
}

impl fmt::Display for EventOverlap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} claim `{}` overlaps", self.channel, self.claimed)
    }
}

impl EventPrefixPolicy {
    /// A feature that owns no hub event.
    pub const NONE: Self = Self {
        exact: &[],
        prefixes: &[],
        roster_prefixes: &[],
        artifact_types: &[],
    };

    /// True when this policy declares no event types, prefixes, roster prefixes, or artifact types.
    pub const fn is_empty(&self) -> bool {
        self.exact.is_empty()
            && self.prefixes.is_empty()
            && self.roster_prefixes.is_empty()
            && self.artifact_types.is_empty()
    }

    /// Whether this policy owns a top-level event `type`.
    pub fn owns_type(&self, kind: &str) -> bool {
        self.exact.contains(&kind) || self.prefixes.iter().any(|p| kind.starts_with(p))
    }

    /// Whether this policy owns an `agent-roster` event with sub-kind `sub`.
    pub fn owns_roster(&self, sub: &str) -> bool {
        self.roster_prefixes.iter().any(|p| sub.starts_with(p))
    }

    /// Whether this policy owns an `artifact-updated` event with `artifact_type` (or `kind`) `sub`.
    pub fn owns_artifact(&self, sub: &str) -> bool {
        self.artifact_types.contains(&sub)
    }

    /// Finds every event claim in `self` or `other` that overlaps between the two policies.
    pub fn overlaps(&self, other: &Self) -> Vec<EventOverlap> {
        let mut found = Vec::new();
        for (a, b) in [(self, other), (other, self)] {
            for &claim in a.exact.iter().chain(a.prefixes) {
                if b.owns_type(claim) {
                    push_unique(
                        &mut found,
                        EventOverlap {
                            channel: "event type",
                            claimed: claim,
                        },
                    );
                }
            }
            for &prefix in a.roster_prefixes {
                if b.owns_roster(prefix) {
                    push_unique(
                        &mut found,
                        EventOverlap {
                            channel: "agent-roster kind",
                            claimed: prefix,
                        },
                    );
                }
            }
            for &kind in a.artifact_types {
                if b.owns_artifact(kind) {
                    push_unique(
                        &mut found,
                        EventOverlap {
                            channel: "artifact-updated type",
                            claimed: kind,
                        },
                    );
                }
            }
        }
        found
    }
}

fn push_unique(out: &mut Vec<EventOverlap>, item: EventOverlap) {
    if !out.contains(&item) {
        out.push(item);
    }
}

/// Classifies a hub event against a slice of static feature descriptors.
///
/// Returns the first catalogued [`Module`] whose [`EventPrefixPolicy`] claims the event, or `None`
/// for core events owned by no optional feature.
pub fn classify_event(
    descriptors: &[FeatureDescriptor],
    event_type: &str,
    roster_kind: Option<&str>,
    artifact_type: Option<&str>,
) -> Option<Module> {
    match event_type {
        "agent-roster" => {
            let sub = roster_kind.unwrap_or("");
            descriptors
                .iter()
                .find(|d| d.event_kinds.owns_roster(sub))
                .map(|d| d.module)
        }
        "artifact-updated" => {
            let sub = artifact_type.unwrap_or("");
            descriptors
                .iter()
                .find(|d| d.event_kinds.owns_artifact(sub))
                .map(|d| d.module)
        }
        _ => descriptors
            .iter()
            .find(|d| d.event_kinds.owns_type(event_type))
            .map(|d| d.module),
    }
}
