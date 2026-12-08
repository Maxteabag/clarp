//! Structured git diff inspection and line-comment review formatting for an agent's worktree
//! (feature `review_diff`, issue 872).

use std::path::Path;

use serde::{Deserialize, Serialize};

/// Maximum raw unified diff bytes parsed per request.
pub const MAX_DIFF_BYTES: usize = 512 * 1024;
/// Maximum number of files returned in one diff response.
pub const MAX_DIFF_FILES: usize = 100;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiffLine {
    /// `"context"`, `"add"`, or `"del"`.
    pub kind: &'static str,
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: String,
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiffFile {
    pub path: String,
    pub old_path: String,
    /// `"modified"`, `"added"`, `"deleted"`, or `"renamed"`.
    pub status: String,
    pub binary: bool,
    pub additions: u32,
    pub deletions: u32,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DiffResponse {
    pub available: bool,
    pub cwd: String,
    pub branch: String,
    pub base: String,
    pub truncated: bool,
    pub files: Vec<DiffFile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReviewComment {
    pub path: String,
    pub line: u32,
    #[serde(default)]
    pub end_line: Option<u32>,
    #[serde(default)]
    pub side: Option<String>,
    pub body: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DiffCommentsRequest {
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub comments: Vec<ReviewComment>,
}

/// Validates a user-supplied git base ref (must be non-empty, no leading `-`, no control chars).
pub fn valid_base_ref(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.len() > 200
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    Some(trimmed)
}

/// Computes the structured git diff of `cwd` against `base` (defaulting to `HEAD`).
pub async fn compute(cwd: &str, base: Option<&str>) -> DiffResponse {
    let base_ref = base.unwrap_or("HEAD").to_owned();
    let unavailable = |reason: &str| DiffResponse {
        available: false,
        cwd: cwd.to_owned(),
        branch: String::new(),
        base: base_ref.clone(),
        truncated: false,
        files: Vec::new(),
        reason: Some(reason.to_owned()),
    };

    if cwd.trim().is_empty() || !Path::new(cwd).is_dir() {
        return unavailable("working directory does not exist");
    }

    let check = tokio::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--is-inside-work-tree"])
        .output()
        .await;
    let Ok(check) = check else {
        return unavailable("git is not available");
    };
    if !check.status.success() || String::from_utf8_lossy(&check.stdout).trim() != "true" {
        return unavailable("working directory is not a git worktree");
    }

    let branch = tokio::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .await
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default();

    let output = tokio::process::Command::new("git")
        .args([
            "-C",
            cwd,
            "diff",
            "--unified=3",
            "--no-color",
            "--no-ext-diff",
            &base_ref,
        ])
        .output()
        .await;
    let Ok(output) = output else {
        return unavailable("failed to run git diff");
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let why = if stderr.is_empty() {
            "git diff failed".to_owned()
        } else {
            stderr
        };
        return unavailable(&why);
    }

    let mut truncated = false;
    let raw = if output.stdout.len() > MAX_DIFF_BYTES {
        truncated = true;
        let mut cut = MAX_DIFF_BYTES;
        while cut > 0 && !std::str::from_utf8(&output.stdout[..cut]).is_ok() {
            cut -= 1;
        }
        String::from_utf8_lossy(&output.stdout[..cut]).into_owned()
    } else {
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    let (files, files_truncated) = parse_unified_diff(&raw, MAX_DIFF_FILES);
    DiffResponse {
        available: true,
        cwd: cwd.to_owned(),
        branch,
        base: base_ref,
        truncated: truncated || files_truncated,
        files,
        reason: None,
    }
}

/// Parses standard `git diff --unified=3` output into structured files, hunks, and lines.
pub fn parse_unified_diff(raw: &str, max_files: usize) -> (Vec<DiffFile>, bool) {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut truncated = false;
    let mut current_file: Option<DiffFile> = None;
    let mut current_hunk: Option<DiffHunk> = None;
    let mut old_line: u32 = 0;
    let mut new_line: u32 = 0;

    let flush_hunk = |file: &mut Option<DiffFile>, hunk: &mut Option<DiffHunk>| {
        if let (Some(f), Some(h)) = (file.as_mut(), hunk.take()) {
            f.hunks.push(h);
        }
    };

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush_hunk(&mut current_file, &mut current_hunk);
            if let Some(f) = current_file.take() {
                files.push(f);
                if files.len() >= max_files {
                    truncated = true;
                    break;
                }
            }
            let (old_path, new_path) = parse_diff_git_paths(rest);
            current_file = Some(DiffFile {
                path: new_path,
                old_path,
                status: "modified".to_owned(),
                binary: false,
                additions: 0,
                deletions: 0,
                hunks: Vec::new(),
            });
            continue;
        }

        let Some(file) = current_file.as_mut() else {
            continue;
        };

        if line.starts_with("new file mode ") {
            file.status = "added".to_owned();
        } else if line.starts_with("deleted file mode ") {
            file.status = "deleted".to_owned();
        } else if let Some(from) = line.strip_prefix("rename from ") {
            file.status = "renamed".to_owned();
            file.old_path = from.to_owned();
        } else if let Some(to) = line.strip_prefix("rename to ") {
            file.status = "renamed".to_owned();
            file.path = to.to_owned();
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            file.binary = true;
        } else if line.starts_with("--- ") || line.starts_with("+++ ") || line.starts_with("index ")
        {
            continue;
        } else if line.starts_with("@@ ") {
            flush_hunk(&mut current_file, &mut current_hunk);
            if let Some((os, ol, ns, nl)) = parse_hunk_header(line) {
                old_line = os;
                new_line = ns;
                current_hunk = Some(DiffHunk {
                    header: line.to_owned(),
                    old_start: os,
                    old_lines: ol,
                    new_start: ns,
                    new_lines: nl,
                    lines: Vec::new(),
                });
            }
        } else if let Some(hunk) = current_hunk.as_mut() {
            if let Some(text) = line.strip_prefix('+') {
                file.additions = file.additions.saturating_add(1);
                hunk.lines.push(DiffLine {
                    kind: "add",
                    old_line: None,
                    new_line: Some(new_line),
                    text: text.to_owned(),
                });
                new_line = new_line.saturating_add(1);
            } else if let Some(text) = line.strip_prefix('-') {
                file.deletions = file.deletions.saturating_add(1);
                hunk.lines.push(DiffLine {
                    kind: "del",
                    old_line: Some(old_line),
                    new_line: None,
                    text: text.to_owned(),
                });
                old_line = old_line.saturating_add(1);
            } else if let Some(text) = line.strip_prefix(' ') {
                hunk.lines.push(DiffLine {
                    kind: "context",
                    old_line: Some(old_line),
                    new_line: Some(new_line),
                    text: text.to_owned(),
                });
                old_line = old_line.saturating_add(1);
                new_line = new_line.saturating_add(1);
            }
        }
    }

    flush_hunk(&mut current_file, &mut current_hunk);
    if let Some(f) = current_file {
        if files.len() < max_files {
            files.push(f);
        } else {
            truncated = true;
        }
    }
    (files, truncated)
}

fn parse_diff_git_paths(rest: &str) -> (String, String) {
    let mut parts = rest.splitn(2, " b/");
    let first = parts.next().unwrap_or("");
    let old_path = first.strip_prefix("a/").unwrap_or(first).to_owned();
    let new_path = parts
        .next()
        .map(str::to_owned)
        .unwrap_or_else(|| old_path.clone());
    (old_path, new_path)
}

fn parse_hunk_header(line: &str) -> Option<(u32, u32, u32, u32)> {
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let ranges = &rest[..end];
    let mut parts = ranges.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let (os, ol) = parse_range(old_part)?;
    let (ns, nl) = parse_range(new_part)?;
    Some((os, ol, ns, nl))
}

fn parse_range(part: &str) -> Option<(u32, u32)> {
    if let Some((start, count)) = part.split_once(',') {
        Some((start.parse().ok()?, count.parse().ok()?))
    } else {
        Some((part.parse().ok()?, 1))
    }
}

/// Formats structured review line comments into one message for the agent naming each file and line.
pub fn format_comments_message(summary: Option<&str>, comments: &[ReviewComment]) -> String {
    let mut out = String::from("Diff review comments:\n");
    if let Some(summary) = summary.map(str::trim).filter(|s| !s.is_empty()) {
        out.push('\n');
        out.push_str(summary);
        out.push('\n');
    }
    for comment in comments {
        let path = comment.path.trim();
        let body = comment.body.trim();
        if path.is_empty() || body.is_empty() {
            continue;
        }
        out.push('\n');
        let line_label = match comment.end_line {
            Some(end) if end > comment.line => format!("L{}-L{}", comment.line, end),
            _ => format!("L{}", comment.line),
        };
        let side = comment
            .side
            .as_deref()
            .filter(|s| *s == "old")
            .map_or("", |_| " (old)");
        out.push_str(&format!("- `{path}:{line_label}`{side}: {body}\n"));
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unified_diff_files_hunks_and_lines() {
        let raw = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,3 +10,4 @@ fn demo() {
 let a = 1;
-let b = 2;
+let b = 3;
+let c = 4;
diff --git a/assets/logo.png b/assets/logo.png
Binary files a/assets/logo.png and b/assets/logo.png differ
";
        let (files, truncated) = parse_unified_diff(raw, 100);
        assert!(!truncated);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!(files[0].additions, 2);
        assert_eq!(files[0].deletions, 1);
        assert_eq!(files[0].hunks.len(), 1);
        assert_eq!(files[0].hunks[0].lines.len(), 4);
        assert_eq!(files[0].hunks[0].lines[2].kind, "add");
        assert_eq!(files[0].hunks[0].lines[2].new_line, Some(11));
        assert!(files[1].binary);
    }

    #[test]
    fn formats_line_comments_with_file_and_line() {
        let text = format_comments_message(
            Some("Looks close, two small fixes:"),
            &[
                ReviewComment {
                    path: "src/lib.rs".into(),
                    line: 12,
                    end_line: None,
                    side: None,
                    body: "Handle empty input".into(),
                },
                ReviewComment {
                    path: "src/edge.rs".into(),
                    line: 40,
                    end_line: Some(45),
                    side: Some("old".into()),
                    body: "Keep the old check".into(),
                },
            ],
        );
        assert!(text.contains("Looks close, two small fixes:"));
        assert!(text.contains("`src/lib.rs:L12`: Handle empty input"));
        assert!(text.contains("`src/edge.rs:L40-L45` (old): Keep the old check"));
    }
}
