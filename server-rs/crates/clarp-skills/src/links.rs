//! Tool skill root classification, symlink state inspection, and startup reconciliation actions.

use std::collections::BTreeSet;

/// A tool skill directory managed by Clarp, in canonical output order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Root {
    Claude,
    Codex,
    /// Optional Antigravity root: used when installed; user-owned conflicts skip only this root.
    Agy,
}

impl Root {
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
        }
    }

    /// Whether conflicts in this root skip only its own symlink rather than refusing the change.
    pub fn optional(self) -> bool {
        self == Self::Agy
    }
}

/// Observed state of a skill's entry in one tool folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    /// Nothing exists at the skill path.
    Missing,
    /// A regular file, directory, or symlink pointing outside managed Clarp releases.
    Modified,
    /// Symlink pointing directly to the current release's copy of the skill.
    Healthy,
    /// Symlink pointing to the same skill in another Clarp release tree.
    Outdated,
}

impl Link {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Modified => "modified",
            Self::Healthy => "healthy",
            Self::Outdated => "outdated",
        }
    }
}

/// Raw filesystem observation at a skill's destination path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum At<'a> {
    Nothing,
    /// A directory or file (not a symlink).
    Thing,
    /// A symlink and its resolved target path.
    Link(&'a str),
}

/// Classifies a skill destination relative to this release's `source` and other `releases` roots.
pub fn link_state(at: At<'_>, source: &str, releases: &[&str], name: &str) -> Link {
    let resolved = match at {
        At::Nothing => return Link::Missing,
        At::Thing => return Link::Modified,
        At::Link(resolved) => resolved,
    };
    if resolved == source {
        return Link::Healthy;
    }
    let of_a_release = releases.iter().any(|root| {
        let Some(below) = resolved
            .strip_prefix(root.trim_end_matches('/'))
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return false;
        };
        let parts: Vec<&str> = below.split('/').filter(|part| !part.is_empty()).collect();
        parts.len() == 3 && parts[1] == "skills" && parts[2] == name
    });
    if of_a_release {
        Link::Outdated
    } else {
        Link::Modified
    }
}

/// Returns true if an entry is a Host-managed release symlink (including stale, renamed, or
/// dangling `clarp-*` or `pod-*` symlinks pointing into any configured release root or
/// `clarp-host/releases` / `clarp/releases`).
pub fn is_clarp_release_link(name: &str, at: At<'_>, releases: &[&str]) -> bool {
    if !name.starts_with("clarp-") && !name.starts_with("pod-") {
        return false;
    }
    let At::Link(resolved) = at else {
        return false;
    };
    let in_known_release = releases.iter().any(|root| {
        let Some(below) = resolved
            .strip_prefix(root.trim_end_matches('/'))
            .and_then(|rest| rest.strip_prefix('/'))
        else {
            return false;
        };
        let parts: Vec<&str> = below.split('/').filter(|part| !part.is_empty()).collect();
        parts.len() == 3 && parts[1] == "skills"
    });
    if in_known_release {
        return true;
    }
    let parts: Vec<&str> = resolved
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    parts.len() >= 5
        && matches!(parts[parts.len() - 5], "clarp-host" | "clarp")
        && parts[parts.len() - 4] == "releases"
        && parts[parts.len() - 2] == "skills"
}

/// Whether Antigravity's skills folder is usable (parent exists and target is not a broken link).
pub fn agy_usable(parent_is_dir: bool, is_link: bool, is_dir: bool) -> bool {
    parent_is_dir && (!is_link || is_dir)
}

/// Deduplicates offered roots that resolve to the same physical directory, preserving order.
pub fn distinct(offered: &[(Root, String)]) -> Vec<Root> {
    let mut seen: Vec<&str> = Vec::new();
    let mut kept = Vec::new();
    for (root, resolved) in offered {
        if !seen.contains(&resolved.as_str()) {
            seen.push(resolved);
            kept.push(*root);
        }
    }
    kept
}

/// Action to execute at one skill destination in one tool root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    /// Create or replace a symlink pointing to this release's skill directory.
    Link,
    /// Remove an existing Clarp symlink.
    Unlink,
    /// Leave the destination untouched.
    Leave,
}

/// Startup reconciliation decision for a skill link: repairs enabled links, removes disabled or
/// retired Clarp links, and preserves foreign entries.
pub fn at_start(link: Link, enabled: bool) -> Act {
    match (enabled, link) {
        (true, Link::Missing | Link::Outdated) => Act::Link,
        (false, Link::Healthy | Link::Outdated) => Act::Unlink,
        _ => Act::Leave,
    }
}

/// Like [`at_start`], also replacing or removing stale/dangling `clarp-*` release links that
/// point into another Clarp release path outside the current release's tree.
pub fn at_start_for(link: Link, enabled: bool, stale_clarp_link: bool) -> Act {
    if stale_clarp_link && link == Link::Modified {
        return if enabled { Act::Link } else { Act::Unlink };
    }
    at_start(link, enabled)
}

/// Computes the settled set of referenced release directories after reconciliation completes.
/// When `whole` is true (every folder was scanned and flushed), returns `after` verbatim;
/// otherwise unions `before` with `after` (preserving `None` if unknown before).
pub fn settled_releases(
    before: Option<&[String]>,
    after: Vec<String>,
    whole: bool,
) -> Option<Vec<String>> {
    if whole {
        return Some(after);
    }
    let mut all: BTreeSet<String> = before?.iter().cloned().collect();
    all.extend(after);
    Some(all.into_iter().collect())
}
