//! Pure headless presenter for the Artifacts Side Panel: routing, list
//! projection, fingerprinting, zoom math, inline citation extraction, and
//! Living Canvas unified diff / steering / export formatting.

use std::collections::HashSet;
use std::path::PathBuf;

use serde_json::Value;

pub const ZOOM_MIN: f32 = 0.5;
pub const ZOOM_MAX: f32 = 3.0;
pub const ZOOM_STEP: f32 = 0.1;

/// How an artifact item should open when selected inside `ArtifactSidePanel`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelRoute {
    Report,
    Pdf,
    ImageFile,
    Summary,
}

/// One extracted citation reference (web URL or local `file://` line range)
/// collected from an assistant reply for inline chips and the Sources drawer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Citation {
    pub kind: String,
    pub label: String,
    pub title: String,
    pub snippet: String,
    pub target: String,
}

/// One revision snapshot tracked inside the Living Canvas version history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CanvasRevision {
    pub version: i32,
    pub label: String,
    pub summary: String,
    pub stamp: String,
    pub text: String,
}

/// One line in a unified diff comparing two Living Canvas revisions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: &'static str,
    pub line_no: String,
    pub text: String,
}

/// Pure view-model for one row in the side panel's chat artifacts switcher.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PanelArtifactItemVm {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub stamp: String,
    pub active: bool,
}

/// Projected chat-artifacts list with ordered IDs and active index.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PanelArtifactListVm {
    pub ids: Vec<String>,
    pub items: Vec<PanelArtifactItemVm>,
    pub current_index: i32,
}

pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// True when `artifact` is a PDF `file` artifact that renders inline.
pub fn is_pdf_artifact(artifact: &Value) -> bool {
    if artifact.get("type").and_then(Value::as_str) != Some("file") {
        return false;
    }
    let mime = artifact
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if mime == "application/pdf" || mime.ends_with("/pdf") {
        return true;
    }
    for key in ["file_name", "url", "title"] {
        if let Some(s) = artifact.get(key).and_then(Value::as_str) {
            let trimmed = s.split('?').next().unwrap_or(s).trim();
            if trimmed.len() >= 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case(".pdf") {
                return true;
            }
        }
    }
    false
}

/// True when `artifact` is a raster image `file` artifact (PNG/JPEG/WebP/GIF/BMP).
pub fn is_image_file_artifact(artifact: &Value) -> bool {
    if artifact.get("type").and_then(Value::as_str) != Some("file") {
        return false;
    }
    let mime = artifact
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();
    if mime.starts_with("image/") && mime != "image/svg+xml" {
        return true;
    }
    for key in ["file_name", "url"] {
        if let Some(s) = artifact.get(key).and_then(Value::as_str) {
            let clean = s.split('?').next().unwrap_or(s).to_ascii_lowercase();
            if [".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp"]
                .iter()
                .any(|ext| clean.ends_with(ext))
            {
                return true;
            }
        }
    }
    false
}

/// Pure routing decision for opening an artifact inside `ArtifactSidePanel`.
pub fn panel_route_for_artifact(artifact: &Value, has_detail: bool) -> PanelRoute {
    let kind = artifact.get("type").and_then(Value::as_str).unwrap_or_default();
    if is_pdf_artifact(artifact) {
        return PanelRoute::Pdf;
    }
    if is_image_file_artifact(artifact) {
        return PanelRoute::ImageFile;
    }
    if (matches!(kind, "plan" | "code_change" | "data" | "release") && has_detail)
        || (kind == "plan" && clarp_core::artifact_summary::plan_marker(artifact).is_some())
        || kind == "html_form"
        || artifact
            .as_object()
            .is_some_and(clarp_core::text::artifact_is_viewable_report)
    {
        return PanelRoute::Report;
    }
    PanelRoute::Summary
}

pub fn kind_badge(artifact: &Value) -> String {
    if is_pdf_artifact(artifact) {
        return "PDF".into();
    }
    if is_image_file_artifact(artifact) {
        return "IMAGE".into();
    }
    let raw = artifact.get("type").and_then(Value::as_str).unwrap_or_default();
    match raw {
        "html_form" => {
            if artifact.get("mode").and_then(Value::as_str) == Some("report")
                || artifact
                    .get("payload")
                    .and_then(|p| p.get("mode"))
                    .and_then(Value::as_str)
                    == Some("report")
            {
                "REPORT".into()
            } else {
                "HTML".into()
            }
        }
        "report" | "document" => "REPORT".into(),
        "plan" => "PLAN".into(),
        "research" => "RESEARCH".into(),
        "code_change" => "DIFF".into(),
        "data" => "TABLE".into(),
        "release" => "RELEASE".into(),
        "file" => "FILE".into(),
        "media" | "image" => "IMAGE".into(),
        "video" => "VIDEO".into(),
        "audio" => "AUDIO".into(),
        "decision" => "DECISION".into(),
        "question" => "QUESTION".into(),
        "" => "ARTIFACT".into(),
        other => other.to_ascii_uppercase(),
    }
}

pub fn artifact_summary(artifact: &Value) -> String {
    for key in ["summary", "subtitle", "description", "status"] {
        if let Some(s) = artifact.get(key).and_then(Value::as_str) {
            let line = one_line(s);
            if !line.is_empty() {
                return line;
            }
        }
    }
    String::new()
}

pub fn artifact_stamp(artifact: &Value) -> String {
    let ts = artifact
        .get("updated_at")
        .or_else(|| artifact.get("created_at"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if ts.is_empty() {
        return String::new();
    }
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

pub fn format_file_size(bytes: i64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1} MB", bytes as f64 / f64::from(1 << 20))
    } else if bytes > 0 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        String::new()
    }
}

/// Lightweight fingerprint so repeated streaming updates skip rebuilding rows
/// when the chat's artifact list and active selection are unchanged.
pub fn list_fingerprint(session: &str, current: &str, artifacts: &[Value]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64 + artifacts.len() * 32);
    let _ = write!(out, "{session}\0{current}\0{}", artifacts.len());
    for a in artifacts {
        let id = a.get("artifact_id").and_then(Value::as_str).unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let kind = a.get("type").and_then(Value::as_str).unwrap_or_default();
        let title = a.get("title").and_then(Value::as_str).unwrap_or_default();
        let file_name = a.get("file_name").and_then(Value::as_str).unwrap_or_default();
        let summary = a.get("summary").and_then(Value::as_str).unwrap_or_default();
        let status = a.get("status").and_then(Value::as_str).unwrap_or_default();
        let ts = a
            .get("updated_at")
            .or_else(|| a.get("created_at"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let _ = write!(
            out,
            "\x1f{id}\x1e{kind}\x1e{title}\x1e{file_name}\x1e{summary}\x1e{status}\x1e{ts}"
        );
    }
    out
}

/// Projects the ordered list of side-panel artifact items and active index.
pub fn project_panel_artifacts(artifacts: &[Value], current_id: &str) -> PanelArtifactListVm {
    let mut ids = Vec::with_capacity(artifacts.len());
    let mut items = Vec::with_capacity(artifacts.len());
    let mut current_index: i32 = -1;
    for (idx, a) in artifacts.iter().enumerate() {
        let id = a
            .get("artifact_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if id.is_empty() {
            continue;
        }
        let title = if a.get("type").and_then(Value::as_str) == Some("file") {
            a.get("file_name")
                .or_else(|| a.get("title"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&id)
                .to_owned()
        } else {
            a.get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&id)
                .to_owned()
        };
        let active = !current_id.is_empty() && id == current_id;
        if active {
            current_index = idx as i32;
        }
        ids.push(id.clone());
        items.push(PanelArtifactItemVm {
            id,
            kind: kind_badge(a),
            title,
            summary: artifact_summary(a),
            stamp: artifact_stamp(a),
            active,
        });
    }
    PanelArtifactListVm {
        ids,
        items,
        current_index,
    }
}

/// Rounds `zoom` onto the 10% step grid and clamps it into `0.5`..=`3.0`.
pub fn normalize_zoom(zoom: f32) -> f32 {
    if !zoom.is_finite() {
        return 1.0;
    }
    ((zoom * 10.0).round() / 10.0).clamp(ZOOM_MIN, ZOOM_MAX)
}

pub fn zoom_label(zoom: f32) -> String {
    format!("{}%", (normalize_zoom(zoom) * 100.0).round() as i32)
}

pub fn step_zoom_value(current: f32, delta: i32) -> f32 {
    let base = if current > 0.0 { current } else { 1.0 };
    normalize_zoom(base + (delta as f32) * ZOOM_STEP)
}

// ---- Inline citations -------------------------------------------------------

fn trim_url_punctuation(url: &str) -> &str {
    url.trim_end_matches(|c: char| {
        matches!(
            c,
            '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '"' | '\''
        )
    })
}

fn clean_snippet(line: &str) -> String {
    let trimmed = line.trim().trim_start_matches(['-', '*', '>', '#', ' ']);
    if trimmed.chars().count() > 130 {
        let mut s: String = trimmed.chars().take(127).collect();
        s.push_str("...");
        s
    } else {
        trimmed.to_owned()
    }
}

fn citation_from_target(target: &str, explicit_title: &str, snippet: &str) -> Option<Citation> {
    let target = trim_url_punctuation(target.trim());
    if target.is_empty() {
        return None;
    }
    if let Some(rest) = target.strip_prefix("file://") {
        let (path_part, frag) = rest.split_once('#').unwrap_or((rest, ""));
        let basename = path_part
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or(path_part);
        let label = if !frag.is_empty() && (frag.starts_with('L') || frag.starts_with('l')) {
            format!("{basename}:{frag}")
        } else {
            basename.to_owned()
        };
        let title = if !explicit_title.trim().is_empty() {
            explicit_title.trim().to_owned()
        } else {
            path_part.to_owned()
        };
        return Some(Citation {
            kind: "file".into(),
            label,
            title,
            snippet: clean_snippet(snippet),
            target: target.to_owned(),
        });
    }
    if target.starts_with("https://") || target.starts_with("http://") {
        let parsed = url::Url::parse(target).ok()?;
        let host = parsed.host_str().unwrap_or_default().trim_start_matches("www.");
        if host.is_empty() {
            return None;
        }
        let title = if !explicit_title.trim().is_empty() {
            explicit_title.trim().to_owned()
        } else {
            let path = parsed.path().trim_matches('/');
            if path.is_empty() {
                host.to_owned()
            } else {
                format!("{host}/{path}")
            }
        };
        return Some(Citation {
            kind: "web".into(),
            label: host.to_owned(),
            title,
            snippet: clean_snippet(snippet),
            target: target.to_owned(),
        });
    }
    None
}

/// Extracts structured web (`https://`, `http://`) and local file (`file://`
/// with optional `#L12-L30` line range) citations from a Markdown reply,
/// skipping fenced code blocks and deduplicating targets in order of appearance.
pub fn extract_citations(markdown: &str) -> Vec<Citation> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut in_fence = false;

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let bytes = raw_line.as_bytes();
        let mut cursor = 0usize;
        let mut covered: Vec<(usize, usize)> = Vec::new();
        while cursor < bytes.len() {
            let Some(open_br) = raw_line[cursor..].find('[') else {
                break;
            };
            let open_br = cursor + open_br;
            let Some(close_br) = raw_line[open_br + 1..].find("](") else {
                cursor = open_br + 1;
                continue;
            };
            let close_br = open_br + 1 + close_br;
            let url_start = close_br + 2;
            let Some(close_par) = raw_line[url_start..].find(')') else {
                cursor = url_start;
                continue;
            };
            let close_par = url_start + close_par;
            let title = &raw_line[open_br + 1..close_br];
            let target = &raw_line[url_start..close_par];
            if let Some(cit) = citation_from_target(target, title, raw_line) {
                covered.push((url_start, close_par));
                if seen.insert(cit.target.clone()) {
                    out.push(cit);
                }
            }
            cursor = close_par + 1;
        }
        for scheme in ["https://", "http://", "file://"] {
            let mut pos = 0usize;
            while let Some(rel) = raw_line[pos..].find(scheme) {
                let start = pos + rel;
                let in_md_link = covered.iter().any(|&(a, b)| start >= a && start <= b);
                let end = raw_line[start..]
                    .find(|c: char| {
                        c.is_whitespace() || matches!(c, '<' | '>' | '`' | ')' | ']')
                    })
                    .map(|e| start + e)
                    .unwrap_or(raw_line.len());
                if !in_md_link {
                    let token = &raw_line[start..end];
                    if let Some(cit) = citation_from_target(token, "", raw_line)
                        && seen.insert(cit.target.clone())
                    {
                        out.push(cit);
                    }
                }
                pos = end.max(start + scheme.len());
            }
        }
    }
    out
}

/// Parses `file:///path/to/file.rs#L10-L25` into `(PathBuf, Option<(start, end)>)`.
pub fn parse_file_url(target: &str) -> Option<(PathBuf, Option<(usize, usize)>)> {
    let rest = target.strip_prefix("file://")?;
    let (raw_path, frag) = rest.split_once('#').unwrap_or((rest, ""));
    let decoded = raw_path.replace("%20", " ");
    if decoded.is_empty() {
        return None;
    }
    let range = if let Some(lines) = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l')) {
        if let Some((a, b)) = lines.split_once('-') {
            let start = a.trim_start_matches(['L', 'l']).parse::<usize>().ok()?;
            let end = b
                .trim_start_matches(['L', 'l'])
                .parse::<usize>()
                .ok()
                .unwrap_or(start);
            Some((start, end.max(start)))
        } else {
            lines.parse::<usize>().ok().map(|n| (n, n))
        }
    } else {
        None
    };
    #[cfg(windows)]
    let path = crate::profile::file_path(target.split_once('#').map_or(target, |(url, _)| url))?;
    #[cfg(unix)]
    let path = PathBuf::from(decoded);
    Some((path, range))
}

// ---- Living Canvas diff, steering, and HTML export --------------------------

/// Extracts the non-empty paragraph or bounded line slice around `byte_offset`
/// so highlight-to-rewrite steering quotes the exact passage the user is on.
pub fn excerpt_around_offset(source: &str, byte_offset: usize) -> String {
    if source.trim().is_empty() {
        return String::new();
    }
    let mut safe = byte_offset.min(source.len());
    while safe > 0 && !source.is_char_boundary(safe) {
        safe -= 1;
    }
    let before = &source[..safe];
    let after = &source[safe..];
    let start = before.rfind("\n\n").map(|i| i + 2).unwrap_or(0);
    let end = after.find("\n\n").map(|i| safe + i).unwrap_or(source.len());
    let paragraph = source[start..end].trim();
    let chosen = if paragraph.is_empty() {
        source.trim()
    } else {
        paragraph
    };
    let lines: Vec<&str> = chosen.lines().take(12).collect();
    let joined = lines.join("\n");
    if joined.chars().count() > 420 {
        let mut out: String = joined.chars().take(417).collect();
        out.push_str("...");
        out
    } else {
        joined
    }
}

/// Formats a clean highlight-to-rewrite steering prompt anchoring the active
/// canvas title and optional quoted excerpt with the user's instruction.
pub fn format_steer_prompt(title: &str, excerpt: &str, instruction: &str) -> String {
    let title = title.trim();
    let excerpt = excerpt.trim();
    let instruction = instruction.trim();
    let mut parts = Vec::new();
    if !title.is_empty() {
        parts.push(format!("Regarding \"{title}\":"));
    }
    if !excerpt.is_empty() {
        let quoted: Vec<String> = excerpt.lines().map(|l| format!("> {l}")).collect();
        parts.push(quoted.join("\n"));
    }
    if !instruction.is_empty() {
        parts.push(instruction.to_owned());
    } else {
        parts.push("Please revise this section in place: ".to_owned());
    }
    parts.join("\n\n")
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Wraps plain text/Markdown into a standalone dark-mode HTML document unless
/// `raw` already starts with an HTML doctype or `<html>` root tag.
pub fn format_html_export_doc(title: &str, raw: &str) -> String {
    if raw.trim_start().starts_with("<!") || raw.trim_start().starts_with("<html") {
        raw.to_owned()
    } else {
        format!(
            "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>{}</title>\
             <style>body{{max-width:820px;margin:40px auto;padding:0 20px;font-family:system-ui,sans-serif;line-height:1.6;background:#131314;color:#e8eaed}}pre{{white-space:pre-wrap;font-family:ui-monospace,monospace;background:#1e1f20;padding:16px;border-radius:8px}}</style>\
             </head><body><h1>{}</h1><pre>{}</pre></body></html>\n",
            html_escape(title),
            html_escape(title),
            html_escape(raw)
        )
    }
}

/// Computes a clean unified line-level diff between `old` and `new`, returning
/// `(diff_lines, added_count, removed_count)`.
pub fn compute_unified_diff(old: &str, new: &str) -> (Vec<DiffLine>, usize, usize) {
    if old == new {
        return (Vec::new(), 0, 0);
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();

    if old_lines.len().saturating_mul(new_lines.len()) > 250_000 {
        let mut prefix = 0;
        while prefix < old_lines.len()
            && prefix < new_lines.len()
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < (old_lines.len() - prefix)
            && suffix < (new_lines.len() - prefix)
            && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let mut out = Vec::new();
        let del_end = old_lines.len() - suffix;
        let add_end = new_lines.len() - suffix;
        let adds = add_end - prefix;
        let dels = del_end - prefix;
        out.push(DiffLine {
            kind: "hunk",
            line_no: String::new(),
            text: format!("@@ -{},{} +{},{} @@", prefix + 1, dels, prefix + 1, adds),
        });
        for (i, line) in old_lines[prefix..del_end].iter().enumerate() {
            out.push(DiffLine {
                kind: "del",
                line_no: format!("{}", prefix + i + 1),
                text: format!("- {line}"),
            });
        }
        for (i, line) in new_lines[prefix..add_end].iter().enumerate() {
            out.push(DiffLine {
                kind: "add",
                line_no: format!("{}", prefix + i + 1),
                text: format!("+ {line}"),
            });
        }
        return (out, adds, dels);
    }

    let m = old_lines.len();
    let n = new_lines.len();
    let mut dp = vec![vec![0u32; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if old_lines[i] == new_lines[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    #[derive(Clone, Copy)]
    enum Op {
        Ctx(usize, usize),
        Del(usize),
        Add(usize),
    }

    let mut ops = Vec::with_capacity(m + n);
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if old_lines[i] == new_lines[j] {
            ops.push(Op::Ctx(i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(Op::Del(i));
            i += 1;
        } else {
            ops.push(Op::Add(j));
            j += 1;
        }
    }
    while i < m {
        ops.push(Op::Del(i));
        i += 1;
    }
    while j < n {
        ops.push(Op::Add(j));
        j += 1;
    }

    let changed: Vec<bool> = ops.iter().map(|op| !matches!(op, Op::Ctx(_, _))).collect();
    let mut include = vec![false; ops.len()];
    const CONTEXT: usize = 2;
    for (idx, &is_chg) in changed.iter().enumerate() {
        if is_chg {
            let lo = idx.saturating_sub(CONTEXT);
            let hi = (idx + CONTEXT + 1).min(ops.len());
            for flag in &mut include[lo..hi] {
                *flag = true;
            }
        }
    }

    let mut out = Vec::new();
    let mut adds = 0usize;
    let mut dels = 0usize;
    let mut in_hunk = false;
    for (idx, op) in ops.iter().enumerate() {
        if !include[idx] {
            in_hunk = false;
            continue;
        }
        if !in_hunk {
            let (o_start, n_start) = match *op {
                Op::Ctx(oi, ni) => (oi + 1, ni + 1),
                Op::Del(oi) => (oi + 1, 1),
                Op::Add(ni) => (1, ni + 1),
            };
            out.push(DiffLine {
                kind: "hunk",
                line_no: String::new(),
                text: format!("@@ -{o_start} +{n_start} @@"),
            });
            in_hunk = true;
        }
        match *op {
            Op::Ctx(_, ni) => out.push(DiffLine {
                kind: "ctx",
                line_no: format!("{}", ni + 1),
                text: format!("  {}", new_lines[ni]),
            }),
            Op::Del(oi) => {
                dels += 1;
                out.push(DiffLine {
                    kind: "del",
                    line_no: format!("{}", oi + 1),
                    text: format!("- {}", old_lines[oi]),
                });
            }
            Op::Add(ni) => {
                adds += 1;
                out.push(DiffLine {
                    kind: "add",
                    line_no: format!("{}", ni + 1),
                    text: format!("+ {}", new_lines[ni]),
                });
            }
        }
    }
    (out, adds, dels)
}
