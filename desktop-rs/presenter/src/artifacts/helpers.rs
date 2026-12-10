// i18n-screen: artifacts

use std::sync::OnceLock;

use clarp_core::tr;
use serde_json::Value;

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

