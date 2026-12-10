//! Pure headless presenter for inline chat Artifact cards, countdown clocks,
//! decision fields, plan progress, structured data tables, and artifact detail
//! Markdown synthesis.

use std::sync::OnceLock;

use clarp_core::json::Object;
use clarp_core::tr;
use clarp_engine::Hydration;
use serde_json::Value;

// i18n-screen: artifacts

/// The most goal history entries the plan viewer lists.
const HISTORY_SHOWN: usize = 50;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactOptionVm {
    pub id: String,
    pub label: String,
    pub detail: String,
    pub recommended: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactHintVm {
    pub key: String,
    pub label: String,
    pub action: String,
    pub chosen: bool,
}

/// Pure Rust view-model for one inline Artifact card.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ArtifactCardVm {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub outcome: String,
    pub failed: bool,
    pub badge: String,
    pub badge_failed: bool,
    pub title: String,
    pub summary: String,
    pub progress: String,
    pub form: bool,
    pub browser: bool,
    pub action: String,
    pub repo: String,
    pub current: String,
    pub current_blocked: bool,
    pub progress_value: f32,
    pub progress_count: String,
    pub revision: String,
    pub release_state: String,
    pub file_info: String,
    pub media_length: String,
    pub media_seconds: i32,
    pub media_state: String,
    pub media_started: i32,
    pub media_text: String,
    pub files: String,
    pub additions: String,
    pub deletions: String,
    pub preview: String,
    pub sources: String,
    pub spec_state: String,
    pub note: String,
    pub question: String,
    pub context: String,
    pub approval: bool,
    pub options: Vec<ArtifactOptionVm>,
    pub pending: bool,
    pub chosen: i32,
    pub allow_custom: bool,
    pub meta: String,
    pub resolved: String,
    pub resolved_ok: bool,
    pub answer: String,
    pub draft: String,
    pub delivery: String,
    pub data_note: String,
    pub head: Vec<String>,
    pub first_row: Vec<String>,
    pub rows_count: String,
    pub countdown_note: String,
    pub countdown_cancelled: bool,
    pub countdown_set: bool,
    pub countdown_at: i32,
    pub countdown_line: String,
}

pub fn text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

pub fn number(value: &Value, key: &str) -> i64 {
    value
        .get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0)
}

/// The epoch second `ArtifactBridge.now` counts from: small integers Slint holds exactly.
pub fn epoch() -> i64 {
    static START: OnceLock<i64> = OnceLock::new();
    *START.get_or_init(|| chrono::Utc::now().timestamp())
}

/// Seconds on the cards' clock now.
pub fn clock_now() -> i32 {
    (chrono::Utc::now().timestamp() - epoch()) as i32
}

/// A directory's path stays under its root: relative, no "..".
pub fn relative_ok(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.starts_with('~')
        && std::path::Path::new(path)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

pub fn host_path(url: &str) -> Option<&str> {
    (url.starts_with('/') && !url.starts_with("//")).then_some(url)
}

/// A render_spec row drawn natively for this client.
pub fn is_drawn_render_spec(artifact: &Value) -> bool {
    artifact.get("type").and_then(Value::as_str) == Some("render_spec")
        && (artifact.get("content_omitted").is_some() || artifact.get("catalog").is_some())
}

/// Before the target the time remaining, for a minute after it "Now", then the time since.
pub fn countdown(target: i64, now: i64) -> (String, String) {
    let delta = target - now;
    let clock = |seconds: i64| {
        let (days, rest) = (seconds / 86_400, seconds % 86_400);
        let hms = format!("{:02}:{:02}:{:02}", rest / 3600, rest % 3600 / 60, rest % 60);
        if days > 0 {
            let tag = clarp_core::i18n::current();
            let days = clarp_core::i18n::format::span(
                tag,
                clarp_core::i18n::format::Span::Days,
                &clarp_core::i18n::format::number(tag, days),
                "",
            );
            format!("{days} {hms}")
        } else {
            hms
        }
    };
    if delta > 0 {
        // i18n: countdown card, label above the time left
        (tr!("Remaining"), clock(delta))
    } else if delta > -60 {
        // i18n: countdown card, label once the target time is reached; with "Now" under it
        let label = tr!("Target reached");
        // i18n: countdown card, shown in place of the time for the first minute after the target (adverb)
        (label, tr!("countdown" => "Now"))
    } else {
        // i18n: countdown card, label above the time passed since the target
        (tr!("Since target"), clock(-delta))
    }
}

/// The status worth a badge (draft, failed, cancelled, expired).
pub fn badge(status: &str) -> String {
    match status {
        // i18n: artifact card, status badge (adjective)
        "draft" => tr!("badge" => "Draft"),
        // i18n: artifact card, status badge (past participle)
        "failed" => tr!("badge" => "Failed"),
        // i18n: artifact card, status badge (past participle)
        "cancelled" => tr!("badge" => "Cancelled"),
        // i18n: artifact card, status badge (past participle)
        "expired" => tr!("badge" => "Expired"),
        _ => String::new(),
    }
}

/// The small capitals over a card: its kind ("CODE CHANGE"), in the app's language.
pub fn card_label(kind: &str) -> String {
    match kind {
        // i18n: artifact card kind label, small capitals: a story
        "story" => tr!("STORY"),
        // i18n: artifact card kind label, small capitals: a plan
        "plan" => tr!("PLAN"),
        // i18n: artifact card kind label, small capitals: a CI workflow run
        "workflow_run" => tr!("WORKFLOW RUN"),
        // i18n: artifact card kind label, small capitals: a software release (noun)
        "release" => tr!("RELEASE"),
        // i18n: artifact card kind label, small capitals: a file (noun)
        "file" => tr!("FILE"),
        // i18n: artifact card kind label, small capitals: a video
        "video" => tr!("VIDEO"),
        // i18n: artifact card kind label, small capitals: an audio recording
        "audio" => tr!("AUDIO"),
        // i18n: artifact card kind label, small capitals: a table or chart (noun)
        "data" => tr!("DATA"),
        // i18n: artifact card kind label, small capitals: a change to code
        "code_change" => tr!("CODE CHANGE"),
        // i18n: artifact card kind label, small capitals: a document
        "document" => tr!("DOCUMENT"),
        // i18n: artifact card kind label, small capitals: a research brief (noun)
        "research" => tr!("RESEARCH"),
        // i18n: artifact card kind label, small capitals: a form to fill in (noun)
        "render_spec" | "html_form" => tr!("FORM"),
        // i18n: artifact card kind label, small capitals: a report (noun)
        "report" => tr!("REPORT"),
        // i18n: artifact card kind label, small capitals: a countdown to a time
        "countdown" => tr!("COUNTDOWN"),
        // i18n: artifact card kind label, small capitals: a decision to make (noun)
        "decision" => tr!("DECISION"),
        // i18n: artifact card kind label, small capitals: a question to answer (noun)
        "question" => tr!("QUESTION"),
        // i18n: artifact card kind label, small capitals: a folder
        "directory" => tr!("DIRECTORY"),
        // i18n: artifact card kind label, small capitals: anything else (noun)
        "item" => tr!("ITEM"),
        other => other.replace('_', " ").to_uppercase(),
    }
}

/// Read-only HTML artifact, or an answer schema that asks nothing.
pub fn is_report(artifact: &Value) -> bool {
    if artifact.get("read_only").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let schema = artifact.get("answer_schema").cloned().unwrap_or(Value::Null);
    let fields = schema
        .get("properties")
        .and_then(Value::as_object)
        .map(|p| p.len());
    fields == Some(0)
        || (fields.is_none() && schema.get("additionalProperties") == Some(&Value::Bool(false)))
}

/// A body's first lines as plain text: blocks separated by " · ", code omitted.
pub fn preview_text(markdown: &str) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let (mut current, mut fenced) = (Vec::new(), false);
    for line in markdown.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let starts = line.trim_start().starts_with('#')
            || line.trim_start().starts_with("- ")
            || line.trim_start().starts_with("* ");
        if line.trim().is_empty() || starts {
            blocks.push(current.join("\n"));
            current.clear();
        }
        if !line.trim().is_empty() {
            current.push(line);
        }
    }
    blocks.push(current.join("\n"));
    blocks
        .iter()
        .map(|b| clarp_core::text::plain_preview_text(b))
        .filter(|b| !b.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// Scalar table cell formatting: true -> Yes, false -> No, null -> —.
pub fn scalar(value: &Value) -> String {
    match value {
        Value::Null => "—".into(),
        // i18n: table card, a yes/no cell
        Value::Bool(true) => tr!("answer" => "Yes"),
        // i18n: table card, a yes/no cell
        Value::Bool(false) => tr!("answer" => "No"),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// A data artifact's columns and rows as text, when it has columns.
pub fn table(artifact: &Value) -> Option<(Vec<String>, Vec<Vec<String>>)> {
    let columns: Vec<String> = artifact.get("columns")?.as_array()?.iter().map(scalar).collect();
    if columns.is_empty() {
        return None;
    }
    let rows = artifact
        .get("rows")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|r| {
                    r.as_array()
                        .map(|cells| cells.iter().map(scalar).collect())
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default();
    Some((columns, rows))
}

/// At most seven cells: six and what is left.
pub fn clipped_cells(cells: &[String], rest: impl Fn(usize) -> String) -> Vec<String> {
    if cells.len() <= 7 {
        return cells.to_vec();
    }
    cells[..6]
        .iter()
        .cloned()
        .chain(std::iter::once(rest(cells.len() - 6)))
        .collect()
}

/// A Markdown table of `rows` under `head`.
pub fn markdown_table(head: &[String], rows: &[Vec<String>]) -> String {
    let cell = |t: &str| t.replace('|', "\\|").replace('\n', " ");
    let line = |cells: &[String]| {
        format!(
            "| {} |",
            cells.iter().map(|c| cell(c)).collect::<Vec<_>>().join(" | ")
        )
    };
    let mut lines = vec![
        line(head),
        format!("|{}|", vec!["---"; head.len()].join("|")),
    ];
    lines.extend(rows.iter().map(|r| line(r)));
    lines.join("\n")
}

/// A plan's items and subtasks, depth first.
pub fn plan_items(plan: &Value) -> Vec<(usize, Value)> {
    fn walk(items: &Value, depth: usize, out: &mut Vec<(usize, Value)>) {
        for item in items.as_array().into_iter().flatten() {
            out.push((depth, item.clone()));
            walk(item.get("subtasks").unwrap_or(&Value::Null), depth + 1, out);
        }
    }
    let mut out = Vec::new();
    walk(plan.get("items").unwrap_or(&Value::Null), 0, &mut out);
    out
}

/// A research artifact's titled https links.
pub fn https_sources(artifact: &Value) -> Vec<(String, String)> {
    artifact
        .get("sources")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|s| (text(s, "title"), text(s, "url")))
        .filter(|(_, url)| url.starts_with("https://"))
        .map(|(title, url)| (if title.is_empty() { url.clone() } else { title }, url))
        .collect()
}

/// Formats a `plan` artifact's items as editable Markdown checklist lines.
pub fn plan_steps_markdown(artifact: &Value) -> String {
    let Some(plan) = artifact.get("plan").filter(|p| p.is_object()) else {
        return String::new();
    };
    let mut lines = Vec::new();
    for (depth, item) in plan_items(plan) {
        let indent = "  ".repeat(depth);
        let mark = match text(&item, "status").as_str() {
            "completed" => "x",
            "in_progress" => "~",
            "blocked" | "failed" => "!",
            _ => " ",
        };
        let title = text(&item, "title");
        if !title.is_empty() {
            lines.push(format!("{indent}- [{mark}] {title}"));
        }
    }
    lines.join("\n")
}

/// Projects all pure inline card fields for one artifact (flat-v1 shape).
pub fn project_artifact_card(
    artifact: &Value,
    opens_in_browser: impl Fn(&Value) -> bool,
) -> ArtifactCardVm {
    let kind = if text(artifact, "type").is_empty() {
        "item".to_owned()
    } else {
        text(artifact, "type")
    };
    let status = text(artifact, "status");
    let outcome = [text(artifact, "conclusion"), status.clone()]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let failed = matches!(
        outcome.as_str(),
        "failed" | "failure" | "timed_out" | "action_required"
    );
    let plan = artifact.get("plan").cloned().unwrap_or(Value::Null);
    let (total, completed) = if kind == "plan" {
        (number(&plan, "total_count"), number(&plan, "completed_count"))
    } else {
        (
            number(artifact, "total_steps"),
            number(artifact, "completed_steps"),
        )
    };
    let progress = if !matches!(kind.as_str(), "plan" | "workflow_run") {
        String::new()
    } else if total > 0 {
        // i18n: plan or workflow card: steps finished of all; {0} finished, {1} in all
        tr!("{0} / {1} completed", completed.max(0), total)
    } else if outcome == "active" {
        // i18n: plan or workflow card: work under way
        tr!("In progress")
    } else {
        String::new()
    };
    let named = if kind == "file" {
        text(artifact, "file_name")
    } else {
        String::new()
    };
    let title = [named, text(artifact, "title"), text(artifact, "file_name")]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_else(|| {
            // i18n: artifact card title when it has none (noun: something an agent published)
            tr!("Artifact")
        });
    let mut item = ArtifactCardVm {
        id: text(artifact, "artifact_id"),
        label: card_label(&kind),
        kind: kind.clone(),
        outcome,
        failed,
        badge: badge(&status),
        badge_failed: status == "failed",
        title,
        summary: text(artifact, "summary"),
        progress,
        form: kind == "html_form",
        ..ArtifactCardVm::default()
    };
    match kind.as_str() {
        "countdown" => {
            fill_countdown_fields(&mut item, artifact, &status);
            item.note = text(artifact, "content").trim().to_owned();
        }
        "decision" | "question" => fill_decision_fields(&mut item, artifact),
        "plan" => fill_plan_fields(&mut item, artifact),
        "directory" => {
            let relative = text(artifact, "relative_path");
            item.repo = relative.clone();
            if relative_ok(&relative)
                && matches!(text(artifact, "root").as_str(), "workspace" | "home")
            {
                // i18n: folder card, button: open the folder in the file manager (imperative)
                item.action = tr!("Open folder");
            } else {
                // i18n: folder card, note: the folder is not on this computer
                item.file_info = tr!("Folder unavailable");
            }
        }
        "workflow_run" => {
            let (total, done) = (
                number(artifact, "total_steps"),
                number(artifact, "completed_steps"),
            );
            item.label = card_label("workflow_run");
            item.current = text(artifact, "current_step");
            item.repo = [
                text(artifact, "workflow_name"),
                if text(artifact, "run_id").is_empty() {
                    String::new()
                } else {
                    // i18n: workflow run card: which run of the workflow; {} is its number
                    tr!("run {}", text(artifact, "run_id"))
                },
            ]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
            if total > 0 {
                item.progress_value = done.clamp(0, total) as f32 / total as f32;
                item.progress_count = format!("{done}/{total}");
            } else if status == "active" {
                item.progress_value = -2.0;
            } else {
                item.progress_value = -1.0;
            }
            if text(artifact, "run_url").starts_with("https://github.com/") {
                // i18n: workflow run card, button (imperative; GitHub stays)
                item.action = tr!("Open in GitHub");
            }
        }
        "release" => {
            item.revision = [text(artifact, "version"), text(artifact, "commit")]
                .into_iter()
                .find(|r| !r.is_empty())
                .unwrap_or_else(|| {
                    // i18n: release card, in place of a version or commit it does not name
                    tr!("Unknown revision")
                });
            item.release_state = match status.as_str() {
                "ready" | "completed" => "ready",
                "failed" => "failed",
                "active" => "active",
                _ => "other",
            }
            .to_owned();
            // i18n: release card, button (imperative)
            item.action = tr!("Open release");
        }
        "file" => {
            let name = text(artifact, "file_name");
            let mime = text(artifact, "mime_type");
            let ext = std::path::Path::new(&name)
                .extension()
                .map(|e| e.to_string_lossy().to_uppercase())
                .unwrap_or_default();
            let sub = mime.rsplit('/').next().unwrap_or_default().to_uppercase();
            // i18n: file card, the file's kind when neither its name nor its type says one (noun)
            let kind = if !ext.is_empty() && ext.len() <= 5 {
                ext
            } else if !sub.is_empty() {
                sub
            } else {
                tr!("File")
            };
            let size = number(artifact, "size_bytes");
            let tag = clarp_core::i18n::current();
            let size = if size >= 1 << 20 {
                // i18n: file card, the file's size in megabytes; {} is the number ("1.5")
                tr!(
                    "{} MB",
                    clarp_core::i18n::format::decimal(tag, size as f64 / f64::from(1 << 20), 1)
                )
            } else if size > 0 {
                // i18n: file card, the file's size in kilobytes; {} is the number ("12.5")
                tr!(
                    "{} KB",
                    clarp_core::i18n::format::decimal(tag, size as f64 / 1024.0, 1)
                )
            } else {
                String::new()
            };
            let info = [kind, size]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            if host_path(&text(artifact, "url")).is_some() {
                item.file_info = info;
                // i18n: file card, button (imperative)
                item.action = tr!("Open file");
            } else {
                // i18n: file card, note: the file is not on this computer; {} is its kind and size ("PDF · 1.5 MB")
                item.file_info = tr!("File unavailable · {}", info);
            }
        }
        "video" => {
            let length = number(artifact, "duration_ms") / 1000;
            if length > 0 {
                item.media_length = format!("{}:{:02}", length / 60, length % 60);
            }
            if host_path(&text(artifact, "url")).is_some() {
                // i18n: video card, button (imperative)
                item.action = tr!("Play video");
            } else {
                // i18n: video card, note: the video is not on this computer
                item.media_text = tr!("Video unavailable");
            }
        }
        "audio" => {
            item.media_state = "idle".to_owned();
            item.media_started = -1;
            let length = number(artifact, "duration_ms") / 1000;
            if length > 0 {
                item.media_length = format!("{}:{:02}", length / 60, length % 60);
                item.media_seconds = length as i32;
            }
            if host_path(&text(artifact, "url")).is_some() {
                // i18n: audio card, button (imperative verb)
                item.action = tr!("verb" => "Play");
            } else {
                // i18n: audio card, note: the audio is not on this computer
                item.media_text = tr!("Audio unavailable");
            }
        }
        "data" => fill_data_fields(&mut item, artifact),
        "code_change" => {
            let repository = text(artifact, "repository");
            let branch = text(artifact, "branch");
            // i18n: code change card, in place of a repository it does not name (noun)
            let repo = if repository.is_empty() {
                tr!("Repository")
            } else {
                repository
            };
            item.repo = if branch.is_empty() {
                repo
            } else {
                format!("{repo} · {branch}")
            };
            if artifact.get("files_changed").is_some() {
                let files = number(artifact, "files_changed");
                // i18n: code change card: how many files changed; {n} is the count
                item.files = tr!("{n} file" | "{n} files" % files);
            }
            if artifact.get("additions").is_some() {
                item.additions = format!("+{}", number(artifact, "additions"));
            }
            if artifact.get("deletions").is_some() {
                item.deletions = format!("−{}", number(artifact, "deletions"));
            }
            if !text(artifact, "diff").is_empty()
                || text(artifact, "source_url").starts_with("https://")
            {
                // i18n: code change card, button: open the change (imperative)
                item.action = tr!("Open change");
            }
        }
        "document" | "research" => {
            let content = text(artifact, "content");
            if !content.trim().is_empty() {
                let html = clarp_core::text::looks_like_html_report(&content);
                let markdown = if html {
                    crate::updates::html_markdown(&content)
                } else {
                    content
                };
                item.preview = preview_text(&markdown).chars().take(600).collect();
                item.action = if kind == "document" {
                    // i18n: document card, button (imperative)
                    tr!("Open document")
                } else {
                    // i18n: research card, button: open the research brief (imperative)
                    tr!("Open research")
                };
                item.browser = html;
            }
            let sources = https_sources(artifact).len();
            if sources > 0 {
                // i18n: research card: how many sources it cites; {n} is the count
                item.sources = tr!("{n} source" | "{n} sources" % sources);
            }
        }
        "render_spec" => {
            item.label = card_label("render_spec");
            if is_drawn_render_spec(artifact) {
                item.spec_state = "loading".to_owned();
            }
        }
        "html_form" => {
            let report = is_report(artifact);
            item.label = card_label(if report { "report" } else { "html_form" });
            item.action = if report {
                // i18n: report card, button (imperative)
                tr!("Open report")
            } else {
                // i18n: form card, button (imperative)
                tr!("Open form")
            };
            item.form = false;
            item.browser = report && !opens_in_browser(artifact);
        }
        _ => {}
    }
    item
}

fn fill_decision_fields(item: &mut ArtifactCardVm, artifact: &Value) {
    let Some(decision) = artifact.get("decision").filter(|d| d.is_object()) else {
        return;
    };
    let status = text(decision, "status");
    item.question = text(decision, "question");
    item.context = text(decision, "context");
    let response = text(decision, "response_type");
    item.approval = response.is_empty() || response == "approval";
    let options: Vec<ArtifactOptionVm> = if item.approval {
        let label = |key: &str, fallback: &str| {
            Some(text(decision, key))
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| fallback.to_owned())
        };
        vec![
            ArtifactOptionVm {
                id: "yes".into(),
                // i18n: decision card, answer button that approves, when the agent names none
                label: label("yes_label", &tr!("answer" => "Yes")),
                ..ArtifactOptionVm::default()
            },
            ArtifactOptionVm {
                id: "no".into(),
                // i18n: decision card, answer button that declines, when the agent names none
                label: label("no_label", &tr!("answer" => "No")),
                ..ArtifactOptionVm::default()
            },
        ]
    } else {
        let recommended = text(decision, "recommended_option_id");
        decision
            .get("options")
            .and_then(Value::as_array)
            .map(|options| {
                options
                    .iter()
                    .map(|o| {
                        let (id, label) = (text(o, "id"), text(o, "label"));
                        let recommended = !recommended.is_empty()
                            && id == recommended
                            && !label.to_lowercase().contains("recommended");
                        ArtifactOptionVm {
                            id,
                            label,
                            detail: text(o, "description"),
                            recommended,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    item.pending = status == "pending";
    item.chosen = -1;
    item.allow_custom = !item.approval
        && decision
            .get("allow_custom_text")
            .and_then(Value::as_bool)
            == Some(true);
    if response == "single_choice" {
        item.options = options.clone();
    }
    if item.pending {
        let mut meta = Vec::new();
        if !text(decision, "priority_reason").is_empty() {
            meta.push(text(decision, "priority_reason"));
        }
        match text(decision, "response_effort").as_str() {
            "quick" | "" => {}
            // i18n: decision card, how long answering takes
            "short" => meta.push(tr!("About a minute")),
            // i18n: decision card, how long answering takes: more than a quick look
            _ => meta.push(tr!("Needs a closer look")),
        }
        let deadline = chrono::DateTime::parse_from_rfc3339(&text(decision, "deadline_at"));
        if let Ok(deadline) = deadline {
            let local = deadline.with_timezone(&chrono::Local);
            let tag = clarp_core::i18n::current();
            let (day, at) = (
                clarp_core::i18n::format::day_month(tag, local.date_naive()),
                clarp_core::i18n::format::time(
                    tag,
                    local.time(),
                    clarp_core::i18n::format::Clock::H24,
                ),
            );
            // i18n: decision card, when the answer is due ("Due Nov 26 at 14:05"); {0} is the day, {1} the time
            meta.insert(0, tr!("Due {0} at {1}", day, at));
        } else if text(decision, "urgency") == "time_sensitive" {
            // i18n: decision card: the answer is urgent
            meta.push(tr!("Time sensitive"));
        }
        if !item.approval && response != "single_choice" {
            // i18n: decision card: this app is too old for the kind of question asked
            meta.push(tr!("Update Pod to answer this kind of question"));
        }
        item.meta = meta.join(" · ");
        if item.approval {
            item.options = options;
        }
        return;
    }
    let (resolved, ok) = match status.as_str() {
        // i18n: decision card once answered: the answer was kept
        "answered" => (tr!("Answer saved"), true),
        // i18n: chat, chip on a resolved decision card: the user approved it (past participle)
        "accepted" => (tr!("preview.decision.approved" => "Approved"), true),
        // i18n: chat, chip on a resolved decision card: the user declined it (past participle)
        "rejected" => (tr!("preview.decision.declined" => "Declined"), false),
        "cancelled" => match text(decision, "resolved_choice").as_str() {
            // i18n: decision card: the agent took the question back
            "withdrawn" => (tr!("Withdrawn by agent"), false),
            // i18n: decision card: the user's chat message answered it instead
            "superseded" => (tr!("Closed by your reply"), false),
            // i18n: chat, chip on a decision card the user discarded (past participle)
            _ => (tr!("preview.decision.discarded" => "Discarded"), false),
        },
        // i18n: chat, chip on a decision card that ran out of time (past participle)
        "expired" => (tr!("preview.decision.expired" => "Expired"), false),
        _ => (String::new(), false),
    };
    item.resolved = resolved;
    item.resolved_ok = ok;
    let answer = decision.get("answer").cloned().unwrap_or(Value::Null);
    let chosen = text(&answer, "option_id");
    item.answer = [text(&answer, "text"), text(&answer, "label")]
        .into_iter()
        .find(|t| !t.is_empty())
        .or_else(|| {
            options
                .iter()
                .find(|o| !chosen.is_empty() && o.id == chosen.as_str())
                .map(|o| o.label.clone())
        })
        .unwrap_or_default();
    if !text(&answer, "text").is_empty() {
        item.chosen = options.len() as i32;
        item.draft = text(&answer, "text");
    } else if let Some(index) = options
        .iter()
        .position(|o| !chosen.is_empty() && o.id == chosen.as_str())
    {
        item.chosen = index as i32;
    }
    if decision.get("delivery_pending").and_then(Value::as_bool) == Some(true) {
        // i18n: decision card: the answer is kept and will reach the agent when it runs
        item.delivery = tr!("Saved. Waiting to deliver to the agent.");
    }
}

fn fill_data_fields(item: &mut ArtifactCardVm, artifact: &Value) {
    let Some((columns, rows)) = table(artifact) else {
        // i18n: table card, note: the table could not be read
        item.data_note = tr!("Structured data unavailable");
        return;
    };
    item.head = clipped_cells(&columns, |more| format!("+{more}"));
    if let Some(first) = rows.first() {
        item.first_row = clipped_cells(first, |_| "…".into());
    }
    // i18n: table card: how many rows the table has; {n} is the count
    item.rows_count = tr!("{n} row" | "{n} rows" % rows.len());
    // i18n: table card, button (imperative)
    item.action = tr!("Open table");
}

fn fill_plan_fields(item: &mut ArtifactCardVm, artifact: &Value) {
    let Some(plan) = artifact.get("plan").filter(|p| p.is_object()) else {
        item.progress_value = -1.0;
        if clarp_core::artifact_summary::plan_marker(artifact).is_some() {
            // i18n: plan card, button (imperative)
            item.action = tr!("Open plan");
        } else {
            // i18n: plan card, note: the plan's steps could not be read
            item.current = tr!("Plan details unavailable");
        }
        return;
    };
    let items = plan_items(plan);
    let done = items
        .iter()
        .filter(|(_, i)| text(i, "status") == "completed")
        .count() as i64;
    let total = match number(plan, "total_count") {
        0 => items.len() as i64,
        total => total,
    };
    item.progress_value = done as f32 / total.max(1) as f32;
    item.progress_count = format!("{done}/{total}");
    item.current = items
        .iter()
        .find(|(_, i)| text(i, "status") == "in_progress")
        .map(|(_, i)| text(i, "title"))
        .unwrap_or_default();
    if item.current.is_empty()
        && let Some((_, blocked)) = items
            .iter()
            .find(|(_, i)| matches!(text(i, "status").as_str(), "blocked" | "failed"))
    {
        item.current = text(blocked, "title");
        item.current_blocked = true;
    }
    // i18n: plan card, button (imperative)
    item.action = tr!("Open plan");
}

fn fill_countdown_fields(item: &mut ArtifactCardVm, artifact: &Value, status: &str) {
    if status == "cancelled" {
        // i18n: countdown card, note: the countdown was cancelled (past participle)
        item.countdown_note = tr!("countdown" => "Cancelled");
        item.countdown_cancelled = true;
        return;
    }
    let Ok(target) = chrono::DateTime::parse_from_rfc3339(&text(artifact, "target_at")) else {
        // i18n: countdown card, note: its target time cannot be read
        item.countdown_note = tr!("Countdown unavailable");
        return;
    };
    let zone = text(artifact, "time_zone");
    item.countdown_set = true;
    item.countdown_at =
        (target.timestamp() - epoch()).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let tag = clarp_core::i18n::current();
    let (day, at) = (
        clarp_core::i18n::format::date(tag, target.date_naive()),
        clarp_core::i18n::format::time(tag, target.time(), clarp_core::i18n::format::Clock::H24),
    );
    // i18n: countdown card, the target as a date and time ("Nov 26, 2026 at 14:05"); {0} is the date, {1} the time
    let when = tr!("{0} at {1}", day, at);
    item.countdown_line = format!("{} · {}", when, if zone.is_empty() { "UTC" } else { &zone });
}

/// Snapshot of card fields needed to project its interactive key hints.
#[derive(Debug, Clone)]
pub struct CardHintInput<'a> {
    pub id: &'a str,
    pub kind: &'a str,
    pub pending: bool,
    pub approval: bool,
    pub allow_custom: bool,
    pub editing: bool,
    pub chosen: i32,
    pub option_labels: Vec<String>,
    pub action: &'a str,
    pub browser: bool,
    pub armed_delete: bool,
}

/// Projects the interactive shortcut hints for an inline artifact card.
pub fn project_card_hints(
    input: &CardHintInput<'_>,
    key_for: impl Fn(&str) -> String,
) -> Vec<ArtifactHintVm> {
    let hint = |key: &str, label: &str, action: &str| ArtifactHintVm {
        key: key.to_owned(),
        label: label.to_owned(),
        action: action.to_owned(),
        chosen: false,
    };
    let mut hints = Vec::new();
    if matches!(input.kind, "decision" | "question") {
        if !input.pending {
            return hints;
        }
        let answers = input.option_labels.len() + usize::from(input.allow_custom);
        if input.approval {
            for (index, label) in input.option_labels.iter().enumerate() {
                hints.push(ArtifactHintVm {
                    chosen: input.chosen == index as i32,
                    ..hint(&(index + 1).to_string(), label, &format!("answer:{index}"))
                });
            }
        }
        if input.editing {
            // i18n: decision card, key hint label: sends the answer (imperative verb)
            hints.push(hint("Enter", &tr!("verb" => "Send"), "send"));
        } else if (0..answers as i32).contains(&input.chosen) {
            // i18n: decision card, key hint: press the chosen answer's number again; {} is that number
            let again = tr!("{} again", input.chosen + 1);
            // i18n: decision card, key hint label: sends the answer (imperative verb)
            hints.push(hint(&again, &tr!("verb" => "Send"), "send"));
        } else if answers > 0 {
            // i18n: decision card, key hint label: sends the answer (imperative verb)
            hints.push(hint("", &tr!("verb" => "Send"), "send"));
        }
        if input.editing {
            // i18n: decision card, key hint label: Esc leaves the typed answer kept as a draft (imperative)
            hints.push(hint("Esc", &tr!("Keep draft"), "keep-draft"));
        } else {
            // i18n: decision card, key hint label: discards the decision (imperative verb)
            hints.push(hint(&key_for("artifact-discard"), &tr!("verb" => "Discard"), "discard"));
        }
        return hints;
    }
    if !input.action.is_empty() {
        hints.push(hint(&key_for("artifact-open"), input.action, "open"));
    }
    if input.browser {
        // i18n: artifact card, key hint label (imperative)
        hints.push(hint(&key_for("open-in-browser"), &tr!("Open in browser"), "browser"));
    }
    if input.kind == "audio" {
        // i18n: audio card, key hint label: arrow keys move back or forward in the audio (imperative verb)
        hints.push(hint(
            &format!("{}/{}", key_for("artifact-back"), key_for("artifact-forward"))
                .replace("Left/Right", "←/→"),
            &tr!("verb" => "Seek"),
            "seek",
        ));
        // i18n: audio card, key hint label: stops playback (imperative verb)
        hints.push(hint(&key_for("artifact-stop"), &tr!("verb" => "Stop"), "stop"));
    }
    let delete_label = if input.armed_delete {
        // i18n: artifact card, second-press confirmation label beside Delete key (verb phrase)
        tr!("Confirm delete")
    } else {
        // i18n: artifact card, key hint label: removes the artifact from Clarp (imperative verb)
        tr!("verb" => "Delete")
    };
    hints.push(hint(&key_for("artifact-discard"), &delete_label, "discard"));
    hints
}

/// Goal history Markdown lines under a plan's steps, newest first.
pub fn goal_history_lines(plan: &Value, hydration: Hydration) -> Vec<String> {
    let Some(goal) = plan.get("goal").filter(|g| g.is_object()) else {
        return Vec::new();
    };
    // i18n: plan viewer, heading over the goal's past events (Markdown heading text)
    let mut lines = vec![String::new(), format!("## {}", tr!("Goal history")), String::new()];
    let Some(history) = goal.get("history").and_then(Value::as_array) else {
        if goal.get("history_omitted").is_none() {
            return Vec::new();
        }
        lines.push(match hydration {
            // i18n: plan viewer: the goal history did not load; {} is why
            Hydration::Failed(why) => format!("*{}*", tr!("Not loaded: {}", why)),
            // i18n: plan viewer: the goal history is being read
            _ => format!("*{}*", tr!("Loading…")),
        });
        return lines;
    };
    if history.is_empty() {
        return Vec::new();
    }
    for entry in history.iter().rev().take(HISTORY_SHOWN) {
        let at = entry
            .get("at")
            .and_then(Value::as_i64)
            .and_then(chrono::DateTime::from_timestamp_millis);
        let when = at
            .map(|t| {
                let local = t.with_timezone(&chrono::Local);
                let tag = clarp_core::i18n::current();
                format!(
                    "{} {}",
                    clarp_core::i18n::format::date_short(tag, local.date_naive()),
                    clarp_core::i18n::format::time(
                        tag,
                        local.time(),
                        clarp_core::i18n::format::Clock::H24
                    )
                )
            })
            .unwrap_or_default();
        let kind = text(entry, "kind").replace('_', " ");
        lines.push(format!(
            "- {}",
            [when, kind]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join(" · ")
        ));
    }
    if history.len() > HISTORY_SHOWN {
        // i18n: plan viewer, goal history: how many older events are not listed; {n} is the count
        lines.push(format!(
            "- *{}*",
            tr!("{n} earlier" | "{n} earlier" % (history.len() - HISTORY_SHOWN))
        ));
    }
    lines
}

/// Projects the full report-viewer object for an artifact without a raw report
/// body (`plan`, `research`, `release`, `code_change`, `data`).
pub fn project_artifact_detail(
    artifact: &Value,
    id: &str,
    hydration: Hydration,
    report_for_artifact: Option<Object>,
    opens_in_browser: impl Fn(&Value) -> bool,
) -> Option<Object> {
    let card = project_artifact_card(artifact, opens_in_browser);
    let mut from_html = false;
    let (summary, body) = match text(artifact, "type").as_str() {
        "plan" => {
            let plan = artifact.get("plan").filter(|p| p.is_object())?;
            let goal_summary = match plan.get("goal") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Object(obj)) => obj
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                _ => String::new(),
            };
            // i18n: plan viewer summary: steps done of all; {} is "3/5"
            let summary = [
                text(plan, "title"),
                goal_summary,
                tr!("{} done", card.progress_count),
            ]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" · ");
            let cell = |t: String| t.replace('|', "\\|");
            // i18n: plan viewer, table column header: the plan's step (noun)
            let step = tr!("plan table" => "Step");
            // i18n: plan viewer, table column header: the step's state (noun)
            let state_head = tr!("plan table" => "State");
            let mut rows = vec![format!("| {step} | {state_head} |"), "|---|---|".to_owned()];
            for (depth, i) in plan_items(plan) {
                let (mark, state) = match text(&i, "status").as_str() {
                    // i18n: plan viewer, a step's state: finished
                    "completed" => ("✓", tr!("plan step" => "done")),
                    // i18n: plan viewer, a step's state: being worked on
                    "in_progress" => ("▶", tr!("plan step" => "under way")),
                    // i18n: plan viewer, a step's state: stuck or failed
                    "blocked" | "failed" => ("✕", tr!("plan step" => "blocked")),
                    // i18n: plan viewer, a step's state: not started
                    _ => ("○", tr!("plan step" => "to do")),
                };
                let detail = text(&i, "detail");
                let indent = "↳ ".repeat(depth);
                let state = if detail.is_empty() {
                    state
                } else {
                    format!("{state} · *{}*", cell(detail))
                };
                rows.push(format!("| {indent}{mark} {} | {state} |", cell(text(&i, "title"))));
            }
            let mut lines = rows;
            lines.extend(goal_history_lines(plan, hydration));
            (summary, lines.join("\n"))
        }
        "research" => {
            let report = report_for_artifact.unwrap_or_default();
            let body = clarp_core::json::string(&report, "body");
            from_html = clarp_core::json::boolean(&report, "isHtml");
            let mut markdown = if from_html {
                crate::updates::html_markdown(&body)
            } else {
                body
            };
            let sources = https_sources(artifact);
            if !sources.is_empty() {
                let escape = |t: &str| t.replace('[', "\\[").replace(']', "\\]");
                let list: Vec<String> = sources
                    .iter()
                    .map(|(title, url)| format!("- [{}]({url})", escape(title)))
                    .collect();
                // i18n: research viewer, heading over the list of sources (Markdown heading text)
                markdown = format!("{markdown}\n\n## {}\n\n{}", tr!("Sources"), list.join("\n"));
            }
            (text(artifact, "summary"), markdown)
        }
        "release" => {
            let labels = [
                // i18n: release viewer, table row label (noun)
                (tr!("Version"), "version"),
                // i18n: release viewer, table row label: the build number (noun)
                (tr!("release" => "Build"), "build"),
                // i18n: release viewer, table row label: the commit (noun)
                (tr!("Revision"), "commit"),
                // i18n: release viewer, table row label (noun)
                (tr!("Repository"), "repository"),
            ];
            let facts: Vec<Vec<String>> = labels
                .iter()
                .filter_map(|(label, key)| {
                    Some(text(artifact, key))
                        .filter(|v| !v.is_empty())
                        .map(|v| vec![label.clone(), v])
                })
                .collect();
            let mut parts = Vec::new();
            if !facts.is_empty() {
                // i18n: release viewer, table header over the release's facts (noun: a software release, not the verb)
                parts.push(markdown_table(&[tr!("noun" => "Release"), card.title.clone()], &facts));
            }
            let notes = text(artifact, "content");
            if !notes.trim().is_empty() {
                parts.push(notes);
            }
            let source = text(artifact, "source_url");
            if source.starts_with("https://") {
                // i18n: release viewer, link to the release's source page (imperative)
                parts.push(format!("[{}]({source})", tr!("Open source")));
            }
            let build = text(artifact, "build");
            // i18n: release viewer summary: the revision, then its build; {0} the revision, {1} the build number
            (
                if build.is_empty() {
                    card.revision.clone()
                } else {
                    tr!("{0} · build {1}", card.revision, build)
                },
                parts.join("\n\n"),
            )
        }
        "code_change" => {
            let commit = text(artifact, "commit");
            let summary = if commit.is_empty() {
                card.repo.clone()
            } else {
                format!("{} · {commit}", card.repo)
            };
            let mut parts = Vec::new();
            let stats = [
                card.files.clone(),
                card.additions.clone(),
                card.deletions.clone(),
            ]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>();
            if !stats.is_empty() {
                parts.push(stats.join(" · "));
            }
            let diff = text(artifact, "diff");
            if !diff.is_empty() {
                parts.push(format!("```diff\n{}\n```", diff.trim_end()));
            }
            let source = text(artifact, "source_url");
            if source.starts_with("https://") {
                // i18n: code change viewer, link to the change's source page (imperative)
                parts.push(format!("[{}]({source})", tr!("Open source")));
            }
            (summary, parts.join("\n\n"))
        }
        "data" => {
            let (columns, rows) = table(artifact)?;
            let mut parts = Vec::new();
            let chart = artifact.get("chart").cloned().unwrap_or(Value::Null);
            let at = |key: &str, fallback: usize| {
                columns
                    .iter()
                    .position(|c| *c == text(&chart, key))
                    .unwrap_or(fallback)
            };
            if matches!(text(&chart, "kind").as_str(), "bar" | "line") {
                let (category, value) = (at("category_column", 0), at("value_column", 1));
                let points: Vec<(String, f64)> = rows
                    .iter()
                    .take(30)
                    .filter_map(|r| {
                        Some((r.get(category)?.clone(), r.get(value)?.parse::<f64>().ok()?))
                    })
                    .collect();
                let top = points
                    .iter()
                    .map(|(_, v)| v.abs())
                    .fold(0.0, f64::max)
                    .max(f64::MIN_POSITIVE);
                let bars: Vec<Vec<String>> = points
                    .iter()
                    .map(|(c, v)| {
                        vec![
                            c.clone(),
                            format!(
                                "{} {v}",
                                "━".repeat(((v.abs() / top) * 24.0).round() as usize)
                            ),
                        ]
                    })
                    .collect();
                if !bars.is_empty() {
                    parts.push(markdown_table(
                        &[
                            columns[category].clone(),
                            columns.get(value).cloned().unwrap_or_default(),
                        ],
                        &bars,
                    ));
                }
            }
            parts.push(markdown_table(&columns, &rows[..rows.len().min(500)]));
            // i18n: table viewer summary: rows, then how many columns; {n} is the column count
            let columns_said = tr!("{n} column" | "{n} columns" % columns.len());
            (format!("{} · {}", card.rows_count, columns_said), parts.join("\n\n"))
        }
        _ => return None,
    };
    serde_json::json!({
        "artifact_id": id,
        "title": card.title,
        "summary": summary,
        "type": card.kind,
        "isHtml": from_html,
        "converted": true,
        "kind": card.label,
        "body": body,
    })
    .as_object()
    .cloned()
}
