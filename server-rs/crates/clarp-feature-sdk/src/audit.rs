//! Pure contract and workspace boundary verification helpers for plug-and-play features.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

use clarp_protocol::modules::Module;

use crate::descriptor::FeatureDescriptor;
use crate::events::EventOverlap;

/// A violation discovered while auditing a feature catalog's static contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogViolation {
    /// A non-baseline module from `Module::OPTIONAL` is missing from the catalog.
    MissingOptionalModule(Module),
    /// A baseline module (`Module::STANDARD`) appeared in the optional feature catalog.
    BaselineModuleInOptionalCatalog(Module),
    /// The same `Module` appears more than once in the catalog.
    DuplicateModule(Module),
    /// Two features claim overlapping hub events.
    EventOverlap {
        first: Module,
        second: Module,
        overlap: EventOverlap,
    },
    /// Two features claim the same `FEATURES` capability key.
    DuplicateCapability {
        first: Module,
        second: Module,
        capability: &'static str,
    },
    /// Two features claim the same `clarp-admin` subcommand.
    DuplicateAdminCommand {
        first: Module,
        second: Module,
        command: &'static str,
    },
    /// Two features claim the same agent tool name.
    DuplicateAgentTool {
        first: Module,
        second: Module,
        tool: &'static str,
    },
}

impl fmt::Display for CatalogViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingOptionalModule(module) => {
                write!(f, "optional module `{module}` is missing from catalog")
            }
            Self::BaselineModuleInOptionalCatalog(module) => {
                write!(
                    f,
                    "baseline module `{module}` must not appear in optional catalog"
                )
            }
            Self::DuplicateModule(module) => {
                write!(f, "module `{module}` appears more than once in catalog")
            }
            Self::EventOverlap {
                first,
                second,
                overlap,
            } => write!(f, "modules `{first}` and `{second}`: {overlap}"),
            Self::DuplicateCapability {
                first,
                second,
                capability,
            } => write!(
                f,
                "capability `{capability}` claimed by both `{first}` and `{second}`"
            ),
            Self::DuplicateAdminCommand {
                first,
                second,
                command,
            } => write!(
                f,
                "admin command `{command}` claimed by both `{first}` and `{second}`"
            ),
            Self::DuplicateAgentTool {
                first,
                second,
                tool,
            } => write!(
                f,
                "agent tool `{tool}` claimed by both `{first}` and `{second}`"
            ),
        }
    }
}

/// Summary produced by [`FeatureBoundaryAudit::audit_source_line_ceiling`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLineAuditReport {
    pub crate_count: usize,
    pub files_checked: usize,
    pub max_observed_lines: usize,
    pub offenders: Vec<String>,
}

/// Pure boundary and contract verification helpers for the Clarp workspace and feature catalog.
pub struct FeatureBoundaryAudit;

impl FeatureBoundaryAudit {
    /// Audits a catalog of [`FeatureDescriptor`]s for:
    /// - complete 1:1 coverage of `Module::OPTIONAL` (no missing, duplicate, or baseline modules),
    /// - strictly disjoint hub event prefix/exact/roster/artifact policies,
    /// - unique `FEATURES` capability claims,
    /// - unique `clarp-admin` commands and agent tool names.
    pub fn audit_catalog(descriptors: &[FeatureDescriptor]) -> Result<(), Vec<CatalogViolation>> {
        let mut violations = Vec::new();
        let mut seen_modules = BTreeSet::new();

        for descriptor in descriptors {
            if Module::STANDARD.contains(&descriptor.module) {
                violations.push(CatalogViolation::BaselineModuleInOptionalCatalog(
                    descriptor.module,
                ));
            }
            if !seen_modules.insert(descriptor.module) {
                violations.push(CatalogViolation::DuplicateModule(descriptor.module));
            }
        }

        for optional in Module::OPTIONAL {
            if !seen_modules.contains(&optional) {
                violations.push(CatalogViolation::MissingOptionalModule(optional));
            }
        }

        let mut cap_owners: BTreeMap<&'static str, Module> = BTreeMap::new();
        let mut cmd_owners: BTreeMap<&'static str, Module> = BTreeMap::new();
        let mut tool_owners: BTreeMap<&'static str, Module> = BTreeMap::new();

        for (i, a) in descriptors.iter().enumerate() {
            for &cap in a.capabilities {
                if let Some(&first) = cap_owners.get(cap)
                    && first != a.module
                {
                    violations.push(CatalogViolation::DuplicateCapability {
                        first,
                        second: a.module,
                        capability: cap,
                    });
                } else {
                    cap_owners.insert(cap, a.module);
                }
            }
            if let Some(cmd) = a.admin_command {
                if let Some(&first) = cmd_owners.get(cmd)
                    && first != a.module
                {
                    violations.push(CatalogViolation::DuplicateAdminCommand {
                        first,
                        second: a.module,
                        command: cmd,
                    });
                } else {
                    cmd_owners.insert(cmd, a.module);
                }
            }
            if let Some(tool) = a.agent_tool {
                if let Some(&first) = tool_owners.get(tool)
                    && first != a.module
                {
                    violations.push(CatalogViolation::DuplicateAgentTool {
                        first,
                        second: a.module,
                        tool,
                    });
                } else {
                    tool_owners.insert(tool, a.module);
                }
            }

            for b in &descriptors[i + 1..] {
                for overlap in a.event_kinds.overlaps(b.event_kinds) {
                    violations.push(CatalogViolation::EventOverlap {
                        first: a.module,
                        second: b.module,
                        overlap,
                    });
                }
            }
        }

        if violations.is_empty() {
            Ok(())
        } else {
            Err(violations)
        }
    }

    /// Recursively collects every `.rs` file beneath `dir`.
    pub fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
        for entry in entries {
            let path = entry
                .map_err(|e| format!("failed to read entry in {}: {e}", dir.display()))?
                .path();
            if path.is_dir() {
                Self::collect_rs_files(&path, out)?;
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
        Ok(())
    }

    /// Recursively discovers every crate `src/` directory beneath `crates_dir`
    /// (including nested member crates such as `clarp-kernel/provider-hook`).
    pub fn collect_crate_src_dirs(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let src_dir = dir.join("src");
        if dir.join("Cargo.toml").is_file() && src_dir.is_dir() {
            out.push(src_dir);
        }
        let entries = std::fs::read_dir(dir)
            .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
        for entry in entries {
            let path = entry
                .map_err(|e| format!("failed to read entry in {}: {e}", dir.display()))?
                .path();
            if !path.is_dir() {
                continue;
            }
            let name = path.file_name().and_then(OsStr::to_str).unwrap_or("");
            if matches!(name, "src" | "tests" | "target" | "benches" | "examples") {
                continue;
            }
            Self::collect_crate_src_dirs(&path, out)?;
        }
        Ok(())
    }

    /// Returns true if a path relative to a crate's `src/` directory is a dedicated test file.
    pub fn is_test_source_path(rel_path: &Path) -> bool {
        let name = rel_path.file_name().and_then(OsStr::to_str).unwrap_or("");
        name == "tests.rs"
            || name.ends_with("_tests.rs")
            || rel_path
                .components()
                .any(|c| c.as_os_str() == OsStr::new("tests"))
    }

    /// Audits every non-test `.rs` file across all crates under `crates_dir` against `min_crates`
    /// and `max_lines`.
    pub fn audit_source_line_ceiling(
        crates_dir: &Path,
        min_crates: usize,
        max_lines: usize,
    ) -> Result<SourceLineAuditReport, String> {
        let mut src_dirs = Vec::new();
        Self::collect_crate_src_dirs(crates_dir, &mut src_dirs)?;
        src_dirs.sort();
        if src_dirs.len() < min_crates {
            return Err(format!(
                "expected at least {min_crates} workspace crate src/ directories under {}, found {}",
                crates_dir.display(),
                src_dirs.len()
            ));
        }

        let mut files_checked = 0usize;
        let mut max_observed_lines = 0usize;
        let mut offenders = Vec::new();

        for src_dir in &src_dirs {
            let rel_crate = src_dir.strip_prefix(crates_dir).unwrap_or(src_dir.as_path());
            let mut files = Vec::new();
            Self::collect_rs_files(src_dir, &mut files)?;
            files.sort();
            if files.is_empty() {
                return Err(format!("{} has no .rs files", rel_crate.display()));
            }
            for file in files {
                let rel = file.strip_prefix(src_dir).unwrap_or(file.as_path());
                if Self::is_test_source_path(rel) {
                    continue;
                }
                let text = std::fs::read_to_string(&file)
                    .map_err(|e| format!("failed to read {}: {e}", file.display()))?;
                let lines = text.lines().count();
                files_checked += 1;
                if lines > max_observed_lines {
                    max_observed_lines = lines;
                }
                if lines > max_lines {
                    offenders.push(format!(
                        "{}/{}: {lines} lines",
                        rel_crate.display(),
                        rel.display()
                    ));
                }
            }
        }

        Ok(SourceLineAuditReport {
            crate_count: src_dirs.len(),
            files_checked,
            max_observed_lines,
            offenders,
        })
    }

    /// Audits source files (such as `main.rs`, `edge.rs`, and `edge/**`) to verify none of them
    /// check `is_enabled(Module::...)` or `modules.is_enabled(...)` directly.
    pub fn audit_no_module_checks(files: &[PathBuf]) -> Result<(), Vec<String>> {
        let mut violations = Vec::new();
        for file in files {
            let text = match std::fs::read_to_string(file) {
                Ok(text) => text,
                Err(err) => {
                    violations.push(format!("failed to read {}: {err}", file.display()));
                    continue;
                }
            };
            for (at, _) in text.match_indices("is_enabled(") {
                let call = &text[at..];
                let call = &call[..call.find(')').unwrap_or(call.len())];
                if call.contains("Module::") {
                    violations.push(format!(
                        "{} checks a module ({call}): make it a PodHostFeature in features::CATALOG",
                        file.display()
                    ));
                }
            }
            if text.contains("modules.is_enabled(") {
                violations.push(format!(
                    "{} asks [modules] directly: ask the feature registry",
                    file.display()
                ));
            }
        }
        if violations.is_empty() {
            Ok(())
        } else {
            Err(violations)
        }
    }

    /// Audits a crate's dependency names against forbidden crates (e.g. `clarp-host`, `axum`) and
    /// optionally forbids `tokio` for pure synchronous crates.
    pub fn audit_crate_dependencies(
        crate_name: &str,
        deps: &[String],
        forbid_tokio: bool,
        forbidden: &[&str],
    ) -> Vec<String> {
        let mut violations = Vec::new();
        for dep in deps {
            if forbidden.contains(&dep.as_str()) {
                violations.push(format!(
                    "{crate_name}/Cargo.toml depends on forbidden crate `{dep}`"
                ));
            }
            if forbid_tokio && dep == "tokio" {
                violations.push(format!(
                    "{crate_name}/Cargo.toml depends on `tokio` (must remain sync and runtime-free)"
                ));
            }
        }
        violations
    }
}
