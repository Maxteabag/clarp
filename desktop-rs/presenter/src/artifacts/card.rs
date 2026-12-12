// i18n-screen: artifacts

use clarp_core::tr;
use serde_json::Value;

use super::helpers::*;
use super::{ArtifactCardVm, ArtifactOptionVm};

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
                // i18n: Artifact cards, fallback label for an attached file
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
                // i18n: Artifact cards, fallback label for a source repository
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

