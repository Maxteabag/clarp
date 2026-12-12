// i18n-screen: artifacts

use clarp_core::json::Object;
use clarp_core::tr;
use clarp_engine::Hydration;
use serde_json::Value;

use super::card::project_artifact_card;
use super::helpers::*;
use super::ArtifactHintVm;
use super::HISTORY_SHOWN;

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
            // i18n: Artifact details, playback shortcut label for moving backward or forward in audio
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
            // i18n: Artifact details, number of earlier entries omitted from the visible history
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
                // i18n: Artifact details, count of completed plan steps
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
                    // i18n: Artifact details, version label with the revision first and the build number second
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
