//! Artifact cards in the chat (iOS `ArtifactCard`): each type's inline
//! fields, the clock countdowns tick on, and what the cards' actions do.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde_json::Value;
use slint::ComponentHandle;

use clarp_engine::{Change, Engine, TranscriptImageReply, TranscriptImageRequest};
use slint::Model;

use crate::{App, AppWindow, ArtifactBridge, ArtifactItem, ArtifactOption, CardHint};
use clarp_core::tr;

// i18n-screen: artifacts


mod browser;
mod downloads;
mod navigation;
mod pictures;
#[cfg(test)]
mod tests;

pub use browser::{
    html_report, open, open_in_browser, open_in_browser_here, rich_html, serve_html_url,
    settle_hydration,
};
pub use downloads::settle_downloads;
pub(crate) use downloads::{open_artifact_externally, open_cached_file_externally};
pub use navigation::{
    COORDINATION_PREFIX, activate, card_heights, card_rect, has_cards, image_key,
    image_view_moved, leave, nudge, on_screen, open_image, receipt_linked, seeking, selectables,
    selected, selected_hints, show_decision, show_work, step, stop, take_return, tile, toggle_live,
};
pub(crate) use navigation::work_target;
pub use pictures::{pictures_landed, with_images};
pub(crate) use pictures::{give_back_freed_memory, matches_media_path, trim_caches};

use browser::opens_in_browser;
use downloads::{POSTERS, relative_ok};
use navigation::{SEEK, card_shown, hint_clicked};

fn text(value: &Value, key: &str) -> String {
    match value.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

fn number(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(0)
}

/// The epoch second `ArtifactBridge.now` counts from: the cards' clock is
/// small integers, which Slint holds exactly.
fn epoch() -> i64 {
    static START: OnceLock<i64> = OnceLock::new();
    *START.get_or_init(|| chrono::Utc::now().timestamp())
}

/// Seconds on the cards' clock now.
pub fn clock_now() -> i32 {
    (chrono::Utc::now().timestamp() - epoch()) as i32
}

/// iOS `CountdownDisplay`: before the target the time remaining, for a
/// minute after it "Now", then the time since.
pub fn countdown(target: i64, now: i64) -> (String, String) {
    let delta = target - now;
    let clock = |seconds: i64| {
        let (days, rest) = (seconds / 86_400, seconds % 86_400);
        let hms = format!("{:02}:{:02}:{:02}", rest / 3600, rest % 3600 / 60, rest % 60);
        if days > 0 {
            let tag = clarp_core::i18n::current();
            let days = clarp_core::i18n::format::span(tag, clarp_core::i18n::format::Span::Days, &clarp_core::i18n::format::number(tag, days), "");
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

/// The status worth a badge (iOS shows draft, failed, cancelled, expired).
fn badge(status: &str) -> String {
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

/// The card's fields for one artifact (the Host's flat-v1 shape).
pub fn artifact_item(artifact: &Value) -> ArtifactItem {
    let kind = if text(artifact, "type").is_empty() { "item".to_owned() } else { text(artifact, "type") };
    let status = text(artifact, "status");
    let outcome = [text(artifact, "conclusion"), status.clone()].into_iter().find(|s| !s.is_empty()).unwrap_or_else(|| "unknown".into());
    let failed = matches!(outcome.as_str(), "failed" | "failure" | "timed_out" | "action_required");
    let plan = artifact.get("plan").cloned().unwrap_or(Value::Null);
    let (total, completed) = if kind == "plan" {
        (number(&plan, "total_count"), number(&plan, "completed_count"))
    } else {
        (number(artifact, "total_steps"), number(artifact, "completed_steps"))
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
    // iOS names only a file card for its file.
    let named = if kind == "file" { text(artifact, "file_name") } else { String::new() };
    let title = [named, text(artifact, "title"), text(artifact, "file_name")].into_iter().find(|s| !s.is_empty()).unwrap_or_else(|| {
        // i18n: artifact card title when it has none (noun: something an agent published)
        tr!("Artifact")
    });
    let mut item = ArtifactItem {
        id: text(artifact, "artifact_id").into(),
        label: card_label(&kind).into(),
        kind: kind.clone().into(),
        outcome: outcome.into(),
        failed,
        badge: badge(&status).into(),
        badge_failed: status == "failed",
        title: title.into(),
        summary: text(artifact, "summary").into(),
        progress: progress.into(),
        form: kind == "html_form",
        ..ArtifactItem::default()
    };
    match kind.as_str() {
        "countdown" => {
            countdown_fields(&mut item, artifact, &status);
            set_note(&mut item, &text(artifact, "content"));
        }
        "decision" | "question" => decision_fields(&mut item, artifact),
        "plan" => plan_fields(&mut item, artifact),
        "directory" => {
            // iOS: the relative path; it opens in the file manager.
            let relative = text(artifact, "relative_path");
            item.repo = relative.clone().into();
            if relative_ok(&relative) && matches!(text(artifact, "root").as_str(), "workspace" | "home") {
                // i18n: folder card, button: open the folder in the file manager (imperative)
                item.action = tr!("Open folder").into();
            } else {
                // i18n: folder card, note: the folder is not on this computer
                item.file_info = tr!("Folder unavailable").into();
            }
        }
        "workflow_run" => {
            // iOS: the step under way and completed/total, a bar when it
            // counts, an indeterminate one while active.
            let (total, done) = (number(artifact, "total_steps"), number(artifact, "completed_steps"));
            item.label = card_label("workflow_run").into();
            item.current = text(artifact, "current_step").into();
            item.repo = [text(artifact, "workflow_name"), if text(artifact, "run_id").is_empty() {
                String::new()
            } else {
                // i18n: workflow run card: which run of the workflow; {} is its number
                tr!("run {}", text(artifact, "run_id"))
            }].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ").into();
            if total > 0 {
                item.progress_value = done.clamp(0, total) as f32 / total as f32;
                item.progress_count = format!("{done}/{total}").into();
            } else if status == "active" {
                item.progress_value = -2.0;
            } else {
                item.progress_value = -1.0;
            }
            if text(artifact, "run_url").starts_with("https://github.com/") {
                // i18n: workflow run card, button (imperative; GitHub stays)
                item.action = tr!("Open in GitHub").into();
            }
        }
        "release" => {
            // iOS's operation body: version ?? commit ?? "Unknown revision".
            item.revision = [text(artifact, "version"), text(artifact, "commit")].into_iter().find(|r| !r.is_empty()).unwrap_or_else(|| {
                // i18n: release card, in place of a version or commit it does not name
                tr!("Unknown revision")
            }).into();
            item.release_state = match status.as_str() {
                "ready" | "completed" => "ready",
                "failed" => "failed",
                "active" => "active",
                _ => "other",
            }
            .into();
            // i18n: release card, button (imperative)
            item.action = tr!("Open release").into();
        }
        "file" => {
            // iOS's detail: the kind (from the type or the name) and size.
            let name = text(artifact, "file_name");
            let mime = text(artifact, "mime_type");
            let ext = std::path::Path::new(&name).extension().map(|e| e.to_string_lossy().to_uppercase()).unwrap_or_default();
            let sub = mime.rsplit('/').next().unwrap_or_default().to_uppercase();
            // i18n: file card, the file's kind when neither its name nor its type says one (noun)
            let kind = if !ext.is_empty() && ext.len() <= 5 { ext } else if !sub.is_empty() { sub } else { tr!("File") };
            let size = number(artifact, "size_bytes");
            let tag = clarp_core::i18n::current();
            let size = if size >= 1 << 20 {
                // i18n: file card, the file's size in megabytes; {} is the number ("1.5")
                tr!("{} MB", clarp_core::i18n::format::decimal(tag, size as f64 / f64::from(1 << 20), 1))
            } else if size > 0 {
                // i18n: file card, the file's size in kilobytes; {} is the number ("12.5")
                tr!("{} KB", clarp_core::i18n::format::decimal(tag, size as f64 / 1024.0, 1))
            } else {
                String::new()
            };
            let info = [kind, size].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ");
            if host_path(&text(artifact, "url")).is_some() {
                item.file_info = info.into();
                // i18n: file card, button (imperative)
                item.action = tr!("Open file").into();
            } else {
                // i18n: file card, note: the file is not on this computer; {} is its kind and size ("PDF · 1.5 MB")
                item.file_info = tr!("File unavailable · {}", info).into();
            }
        }
        "video" => {
            let length = number(artifact, "duration_ms") / 1000;
            if length > 0 {
                item.media_length = format!("{}:{:02}", length / 60, length % 60).into();
            }
            if host_path(&text(artifact, "url")).is_some() {
                // i18n: video card, button (imperative)
                item.action = tr!("Play video").into();
            } else {
                // i18n: video card, note: the video is not on this computer
                item.media_text = tr!("Video unavailable").into();
            }
        }
        "audio" => {
            item.media_state = "idle".into();
            item.media_started = -1;
            let length = number(artifact, "duration_ms") / 1000;
            if length > 0 {
                item.media_length = format!("{}:{:02}", length / 60, length % 60).into();
                item.media_seconds = length as i32;
            }
            if host_path(&text(artifact, "url")).is_some() {
                // i18n: audio card, button (imperative verb)
                item.action = tr!("verb" => "Play").into();
            } else {
                // i18n: audio card, note: the audio is not on this computer
                item.media_text = tr!("Audio unavailable").into();
            }
        }
        "data" => data_fields(&mut item, artifact),
        "code_change" => {
            // iOS: the repository (or "Repository"), the branch, the files
            // and lines changed.
            let repository = text(artifact, "repository");
            let branch = text(artifact, "branch");
            // i18n: code change card, in place of a repository it does not name (noun)
            let repo = if repository.is_empty() { tr!("Repository") } else { repository };
            item.repo = if branch.is_empty() { repo } else { format!("{repo} · {branch}") }.into();
            if artifact.get("files_changed").is_some() {
                let files = number(artifact, "files_changed");
                // i18n: code change card: how many files changed; {n} is the count
                item.files = tr!("{n} file" | "{n} files" % files).into();
            }
            if artifact.get("additions").is_some() {
                item.additions = format!("+{}", number(artifact, "additions")).into();
            }
            if artifact.get("deletions").is_some() {
                item.deletions = format!("−{}", number(artifact, "deletions")).into();
            }
            if !text(artifact, "diff").is_empty() || text(artifact, "source_url").starts_with("https://") {
                // i18n: code change card, button: open the change (imperative)
                item.action = tr!("Open change").into();
            }
        }
        "document" | "research" => {
            let content = text(artifact, "content");
            if !content.trim().is_empty() {
                // HTML reads as its text, Markdown without its marks.
                let html = clarp_core::text::looks_like_html_report(&content);
                let markdown = if html { crate::updates_view::html_markdown(&content) } else { content };
                item.preview = preview_text(&markdown).chars().take(600).collect::<String>().into();
                item.action = if kind == "document" {
                    // i18n: document card, button (imperative)
                    tr!("Open document")
                } else {
                    // i18n: research card, button: open the research brief (imperative)
                    tr!("Open research")
                }
                .into();
                item.browser = html;
            }
            let sources = https_sources(artifact).len();
            if sources > 0 {
                // i18n: research card: how many sources it cites; {n} is the count
                item.sources = tr!("{n} source" | "{n} sources" % sources).into();
            }
        }
        "render_spec" => {
            // A native form: drawn in the card once read (`spec_fields`).
            // Drawn in the card once read (`form_view`), when the Host
            // sent this client the kind (its marker); otherwise a plain card.
            item.label = card_label("render_spec").into();
            if crate::form_view::drawn(artifact) {
                item.spec_state = "loading".into();
            }
        }
        "html_form" => {
            let report = is_report(artifact);
            item.label = card_label(if report { "report" } else { "html_form" }).into();
            item.action = if report {
                // i18n: report card, button (imperative)
                tr!("Open report")
            } else {
                // i18n: form card, button (imperative)
                tr!("Open form")
            }
            .into();
            item.form = false;
            item.browser = report && !opens_in_browser(artifact);
        }
        _ => {}
    }
    item
}

/// The small capitals over a card: its kind ("CODE CHANGE"), in the app's
/// language for the kinds the desktop knows.
pub(crate) fn card_label(kind: &str) -> String {
    // Each line: a card's kind, shown small in capitals above its title (keep it short; capitals where the script has them).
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

/// The Markdown body the card shows under its summary.
fn set_note(item: &mut ArtifactItem, markdown: &str) {
    let markdown = markdown.trim();
    item.note = markdown.into();
    item.note_styled = crate::view::styled(markdown, false);
}

/// What the window holds for the cards beyond the artifacts: the card the
/// keyboard is on and the answers chosen on cards.
pub struct CardState<'a> {
    pub cursor: &'a str,
    pub choices: &'a std::collections::HashMap<String, i32>,
    /// Answers of one's own as typed, and the card whose field is open.
    pub drafts: &'a std::collections::HashMap<String, String>,
    pub editing: &'a str,
    /// Decisions this window has shown pending.
    pub seen_pending: &'a std::collections::HashSet<String>,
}

/// Longest side for decoded video poster thumbnails (off-UI-thread decode).

fn host_path(url: &str) -> Option<&str> {
    (url.starts_with('/') && !url.starts_with("//")).then_some(url)
}

/// The card's playback as the audio has it.
fn media_fields(item: &mut ArtifactItem) {
    let Some(media) = crate::platform::audio::with(|audio| audio.media().cloned()).flatten() else { return };
    if media.artifact != item.id.as_str() {
        return;
    }
    use crate::platform::audio::MediaState;
    let (state, said, action) = match &media.state {
        // i18n: audio card, state while the audio loads
        MediaState::Preparing => ("preparing", tr!("Preparing audio…"), tr!("verb" => "Play")),
        // i18n: audio card, state (verb, ongoing) and its button (imperative verb)
        MediaState::Playing => ("playing", tr!("Playing"), tr!("verb" => "Pause")),
        // i18n: audio card, state (past participle) and its button (imperative verb)
        MediaState::Paused => ("paused", tr!("Paused"), tr!("verb" => "Play")),
        // i18n: audio card button after playback failed (imperative verb)
        MediaState::Failed(why) => ("failed", why.clone(), tr!("verb" => "Play")),
    };
    item.media_state = state.into();
    item.media_text = said.into();
    item.action = action.into();
    item.media_played = media.played.as_secs() as i32;
    // The clock's second this stretch began.
    item.media_started = match media.since {
        Some(since) => clock_now() - since.elapsed().as_secs() as i32,
        None => -1,
    };
}

/// What the cards last showed of playback, to redraw them when it moves.
fn media_snapshot() -> String {
    crate::platform::audio::with(|audio| audio.media().map(|m| format!("{}{:?}{}", m.artifact, m.state, m.played.as_millis()))).flatten().unwrap_or_default()
}

thread_local! {
    static MEDIA_SHOWN: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// Non-decision artifact armed for two-step deletion in chat (first Del/click arms, second deletes).
    static ARMED_DELETE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The audio changed: the cards follow when their playback did.
pub fn media_changed(app: &App) {
    let now = media_snapshot();
    if MEDIA_SHOWN.with(|m| *m.borrow() != now) {
        MEDIA_SHOWN.with(|m| *m.borrow_mut() = now);
        app.refresh(&[Change::Updates]);
    }
}

/// A card as the chat shows it: its fields, whether the keyboard is on it,
/// what it chose and how its latest action went.
pub fn card(artifact: &Value, engine: &Engine, state: &CardState) -> ArtifactItem {
    let overrides = crate::commands::overrides_of(engine);
    card_with_overrides(artifact, engine, state, &overrides)
}

/// Like [`card`], reusing pre-parsed keymap `overrides` across all cards in a
/// transcript refresh pass.
pub fn card_with_overrides(artifact: &Value, engine: &Engine, state: &CardState, overrides: &crate::keymap::Overrides) -> ArtifactItem {
    let mut item = artifact_item(artifact);
    item.selected = !state.cursor.is_empty() && item.id == state.cursor;
    item.status_text = engine.artifact_status(&item.id).into();
    item.status_tone = engine.artifact_status_tone(&item.id).name().into();
    if item.kind == "audio" && !item.action.is_empty() {
        media_fields(&mut item);
    }
    if let Some(poster) = POSTERS.with(|p| p.borrow_mut().get_cloned(item.id.as_str())) {
        item.poster = poster;
        item.has_poster = true;
    }
    if item.pending {
        let choices = item.options.row_count() + usize::from(item.allow_custom);
        item.chosen = state.choices.get(item.id.as_str()).copied().filter(|c| (*c as usize) < choices).unwrap_or(-1);
        item.draft = state.drafts.get(item.id.as_str()).cloned().unwrap_or_default().into();
        item.editing = item.allow_custom && state.editing == item.id.as_str();
    }
    // Answered in this window, it keeps the line it had, so its height.
    item.keep_line = (item.pending && !item.meta.is_empty()) || !item.delivery.is_empty() || state.seen_pending.contains(item.id.as_str());
    item.hints = slint::ModelRc::new(slint::VecModel::from(card_hints(&item, overrides)));
    if item.kind == "render_spec" && !item.spec_state.is_empty() {
        let form = engine.render_spec(&item.id);
        crate::form_view::spec_fields(&mut item, form, artifact.get("answered_label").and_then(Value::as_str));
    }
    item
}

/// A card key as the user bound it (the default spelled as is, without
/// resolving the map, while they have not).
fn card_key(action: &str, overrides: &crate::keymap::Overrides) -> String {
    let default = match action {
        "artifact-open" => "O",
        "artifact-discard" => "Del",
        "artifact-back" => "Left",
        "artifact-forward" => "Right",
        "artifact-stop" => "S",
        _ => "",
    };
    crate::keymap::shown_or("pane", action, overrides, default)
}

/// A card's keys, as its hints show them (and the shortcut bar while the
/// keyboard is on it): what each does, and the action a click runs.
fn card_hints(item: &ArtifactItem, overrides: &crate::keymap::Overrides) -> Vec<CardHint> {
    let hint = |key: &str, label: &str, action: &str| CardHint { key: key.into(), label: label.into(), action: action.into(), chosen: false };
    let key = |action: &str| card_key(action, overrides);
    let mut hints = Vec::new();
    if matches!(item.kind.as_str(), "decision" | "question") {
        if !item.pending {
            return hints;
        }
        let answers = item.options.row_count() + usize::from(item.allow_custom);
        if item.approval {
            for (index, option) in item.options.iter().enumerate() {
                hints.push(CardHint { chosen: item.chosen == index as i32, ..hint(&(index + 1).to_string(), &option.label, &format!("answer:{index}")) });
            }
        }
        // The chosen answer's digit again sends it (Enter is the
        // composer's); a written answer's field sends on its own Enter.
        // Before a choice Send is a button with no key (a click says to
        // choose first).
        if item.editing {
            // i18n: decision card, key hint label: sends the answer (imperative verb)
            hints.push(hint("Enter", &tr!("verb" => "Send"), "send"));
        } else if (0..answers as i32).contains(&item.chosen) {
            // i18n: decision card, key hint: press the chosen answer's number again; {} is that number
            let again = tr!("{} again", item.chosen + 1);
            // i18n: decision card, key hint label: sends the answer (imperative verb)
            hints.push(hint(&again, &tr!("verb" => "Send"), "send"));
        } else if answers > 0 {
            // i18n: decision card, key hint label: sends the answer (imperative verb)
            hints.push(hint("", &tr!("verb" => "Send"), "send"));
        }
        if item.editing {
            // i18n: decision card, key hint label: Esc leaves the typed answer kept as a draft (imperative)
            hints.push(hint("Esc", &tr!("Keep draft"), "keep-draft"));
        } else {
            // i18n: decision card, key hint label: discards the decision (imperative verb)
            hints.push(hint(&key("artifact-discard"), &tr!("verb" => "Discard"), "discard"));
        }
        return hints;
    }
    if !item.action.is_empty() {
        hints.push(hint(&key("artifact-open"), &item.action, "open"));
    }
    if item.browser {
        // i18n: artifact card, key hint label (imperative)
        hints.push(hint(&key("open-in-browser"), &tr!("Open in browser"), "browser"));
    }
    if item.kind == "audio" {
        // i18n: audio card, key hint label: arrow keys move back or forward in the audio (imperative verb)
        hints.push(hint(&format!("{}/{}", key("artifact-back"), key("artifact-forward")).replace("Left/Right", "←/→"), &tr!("verb" => "Seek"), "seek"));
        // i18n: audio card, key hint label: stops playback (imperative verb)
        hints.push(hint(&key("artifact-stop"), &tr!("verb" => "Stop"), "stop"));
    }
    let armed = ARMED_DELETE.with(|a| a.borrow().as_deref() == Some(item.id.as_str()));
    let delete_label = if armed {
        // i18n: artifact card, second-press confirmation label beside Delete key (verb phrase)
        tr!("Confirm delete")
    } else {
        // i18n: artifact card, key hint label: removes the artifact from Clarp (imperative verb)
        tr!("verb" => "Delete")
    };
    hints.push(hint(&key("artifact-discard"), &delete_label, "discard"));
    hints
}

/// Brings a reply's card model to `cards`, in place when the same cards
/// are there (only the ones that changed are set). Preserves/syncs nested
/// `ModelRc` fields (`hints`, `options`, `head`, `first_row`) so unchanged
/// cards keep pointer identity and avoid tearing down Slint widgets on every
/// streaming tick.
pub fn update_cards(model: &slint::VecModel<ArtifactItem>, cards: Vec<ArtifactItem>) {
    let same = model.row_count() == cards.len() && cards.iter().enumerate().all(|(i, c)| model.row_data(i).is_some_and(|m| m.id == c.id));
    if !same {
        model.set_vec(cards);
        return;
    }
    for (index, mut card) in cards.into_iter().enumerate() {
        if let Some(old) = model.row_data(index) {
            crate::model_sync::reuse_nested_model_rc(&old.hints, &mut card.hints);
            crate::model_sync::reuse_nested_model_rc(&old.options, &mut card.options);
            crate::model_sync::reuse_nested_model_rc(&old.head, &mut card.head);
            crate::model_sync::reuse_nested_model_rc(&old.first_row, &mut card.first_row);
            if old != card {
                model.set_row_data(index, card);
            }
        }
    }
}

/// iOS `DecisionResponseView`: while pending the question, why and how
/// urgent, and its answers; once answered, how and with what.
fn decision_fields(item: &mut ArtifactItem, artifact: &Value) {
    let Some(decision) = artifact.get("decision").filter(|d| d.is_object()) else { return };
    let status = text(decision, "status");
    item.question = text(decision, "question").into();
    item.context = text(decision, "context").into();
    let response = text(decision, "response_type");
    item.approval = response.is_empty() || response == "approval";
    let options: Vec<ArtifactOption> = if item.approval {
        let label = |key: &str, fallback: &str| Some(text(decision, key)).filter(|l| !l.is_empty()).unwrap_or_else(|| fallback.to_owned());
        vec![
            // i18n: decision card, answer button that approves, when the agent names none
            ArtifactOption { id: "yes".into(), label: label("yes_label", &tr!("answer" => "Yes")).into(), ..ArtifactOption::default() },
            // i18n: decision card, answer button that declines, when the agent names none
            ArtifactOption { id: "no".into(), label: label("no_label", &tr!("answer" => "No")).into(), ..ArtifactOption::default() },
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
                        let recommended = !recommended.is_empty() && id == recommended && !label.to_lowercase().contains("recommended");
                        ArtifactOption { id: id.into(), label: label.into(), detail: text(o, "description").into(), recommended }
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    item.pending = status == "pending";
    item.chosen = -1;
    item.allow_custom = !item.approval && decision.get("allow_custom_text").and_then(Value::as_bool) == Some(true);
    // A question keeps its options once answered, the answer marked, so
    // its card keeps its height.
    if response == "single_choice" {
        item.options = slint::ModelRc::new(slint::VecModel::from(options.clone()));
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
            let (day, at) = (clarp_core::i18n::format::day_month(tag, local.date_naive()), clarp_core::i18n::format::time(tag, local.time(), clarp_core::i18n::format::Clock::H24));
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
        item.meta = meta.join(" · ").into();
        if item.approval {
            item.options = slint::ModelRc::new(slint::VecModel::from(options));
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
        // Host contract 28: why it was cancelled (iOS's labels).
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
    item.resolved = resolved.into();
    item.resolved_ok = ok;
    let answer = decision.get("answer").cloned().unwrap_or(Value::Null);
    let chosen = text(&answer, "option_id");
    item.answer = [text(&answer, "text"), text(&answer, "label")]
        .into_iter()
        .find(|t| !t.is_empty())
        .or_else(|| options.iter().find(|o| !chosen.is_empty() && o.id == chosen.as_str()).map(|o| o.label.to_string()))
        .unwrap_or_default()
        .into();
    if !text(&answer, "text").is_empty() {
        item.chosen = options.len() as i32;
        item.draft = text(&answer, "text").into();
    } else if let Some(index) = options.iter().position(|o| !chosen.is_empty() && o.id == chosen.as_str()) {
        item.chosen = index as i32;
    }
    if decision.get("delivery_pending").and_then(Value::as_bool) == Some(true) {
        // i18n: decision card: the answer is kept and will reach the agent when it runs
        item.delivery = tr!("Saved. Waiting to deliver to the agent.").into();
    }
}

/// 1-9 on a card: the answer the keyboard chose.
pub fn choose(app: &App, id: &str, index: i32) {
    let Some(card) = card_item(app, id).filter(|c| c.pending) else { return };
    let options = card.options.row_count();
    if index < 0 || index as usize > options || (index as usize == options && !card.allow_custom) {
        return;
    }
    app.artifact_choices.borrow_mut().insert(id.to_owned(), index);
    // The last number is an answer of one's own: its field takes the keyboard.
    *app.artifact_editing.borrow_mut() = if index as usize == options { id.to_owned() } else { String::new() };
    *app.artifact_cursor.borrow_mut() = id.to_owned();
    app.refresh(&[Change::Updates]);
}

/// The card as the open chat shows it.
pub fn card_item(app: &App, id: &str) -> Option<ArtifactItem> {
    app.active_messages()?.iter().flat_map(|row| row.artifacts.iter().collect::<Vec<_>>()).find(|a| a.id == id)
}

/// Sends a decision's chosen answer.
pub fn send(app: &App, id: &str) {
    let Some(artifact) = artifact(app, id) else { return };
    let Some(card) = card_item(app, id).filter(|c| c.pending) else { return };
    let decision = artifact.get("decision").cloned().unwrap_or(Value::Null);
    let own = card.allow_custom && card.chosen == card.options.row_count() as i32;
    if own {
        // iOS caps an answer of one's own at 4,000 characters.
        let written: String = app.artifact_drafts.borrow().get(id).map(|d| d.trim().chars().take(4000).collect()).unwrap_or_default();
        if written.is_empty() {
            // i18n: decision card status: Send was pressed with the own-answer field empty
            app.engine.borrow_mut().set_artifact_problem(id, &tr!("Choose an answer first: write one"));
            app.refresh(&[Change::Updates]);
            return;
        }
        app.artifact_editing.borrow_mut().clear();
        // Sent: the keyboard is back on the chat.
        app.focus_transcript();
        app.engine.borrow_mut().send_decision(id, &text(&decision, "decision_id"), "resolve", serde_json::json!({"answer": {"text": written}}), number(&decision, "revision"));
        pump();
        return;
    }
    let Some(option) = usize::try_from(card.chosen).ok().and_then(|i| card.options.row_data(i)) else {
        // i18n: decision card status: Send was pressed before an answer was chosen (keys 1 to 9 choose)
        app.engine.borrow_mut().set_artifact_problem(id, &tr!("Choose an answer first (1-9)"));
        app.refresh(&[Change::Updates]);
        return;
    };
    let body = if card.approval {
        serde_json::json!({"choice": if option.id == "yes" { "accepted" } else { "rejected" }})
    } else {
        serde_json::json!({"answer": {"option_id": option.id.as_str()}})
    };
    app.engine.borrow_mut().send_decision(id, &text(&decision, "decision_id"), "resolve", body, number(&decision, "revision"));
    pump();
}

/// Discards a pending decision (iOS "Discard") or deletes a non-decision
/// artifact with two-step confirmation (first click/Del arms, second deletes).
pub fn discard(app: &App, id: &str) {
    let Some(artifact) = artifact(app, id) else { return };
    let kind = text(&artifact, "type");
    if matches!(kind.as_str(), "decision" | "question") {
        if !card_item(app, id).is_some_and(|c| c.pending) {
            return;
        }
        let decision = artifact.get("decision").cloned().unwrap_or(Value::Null);
        app.engine.borrow_mut().send_decision(id, &text(&decision, "decision_id"), "dismiss", serde_json::json!({}), number(&decision, "revision"));
        pump();
        return;
    }
    let already_armed = ARMED_DELETE.with(|a| a.borrow().as_deref() == Some(id));
    if !already_armed {
        ARMED_DELETE.with(|a| *a.borrow_mut() = Some(id.to_owned()));
        *app.artifact_cursor.borrow_mut() = id.to_owned();
        app.refresh(&[Change::Updates]);
        return;
    }
    ARMED_DELETE.with(|a| *a.borrow_mut() = None);
    let updated_at = number(&artifact, "updated_at");
    app.engine.borrow_mut().discard_artifact(id, updated_at);
    pump();
}

/// Shows the engine's change at once.
fn pump() {
    if let Some(app) = crate::app() {
        crate::pump_now(&app);
    }
}

fn artifact(app: &App, id: &str) -> Option<Value> {
    // An older one may come from its agent's publications.
    let found = app.engine.borrow().artifact_by_id(id);
    if found.is_none() {
        eprintln!("clarp-slint: no artifact {id}");
    }
    found
}

/// A body's first lines as plain text: its blocks (paragraphs, headings,
/// lists) kept apart by " · ", code left out.
fn preview_text(markdown: &str) -> String {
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
        // A heading or a list item starts a block of its own.
        let starts = line.trim_start().starts_with('#') || line.trim_start().starts_with("- ") || line.trim_start().starts_with("* ");
        if line.trim().is_empty() || starts {
            blocks.push(current.join("\n"));
            current.clear();
        }
        if !line.trim().is_empty() {
            current.push(line);
        }
    }
    blocks.push(current.join("\n"));
    blocks.iter().map(|b| clarp_core::text::plain_preview_text(b)).filter(|b| !b.is_empty()).collect::<Vec<_>>().join(" · ")
}

/// iOS `ArtifactScalar`: true reads Yes, false No, null —.
fn scalar(value: &Value) -> String {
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

/// A data artifact's columns and rows (as text), when it has columns.
fn table(artifact: &Value) -> Option<(Vec<String>, Vec<Vec<String>>)> {
    let columns: Vec<String> = artifact.get("columns")?.as_array()?.iter().map(scalar).collect();
    if columns.is_empty() {
        return None;
    }
    let rows = artifact
        .get("rows")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().map(|r| r.as_array().map(|cells| cells.iter().map(scalar).collect()).unwrap_or_default()).collect())
        .unwrap_or_default();
    Some((columns, rows))
}

/// At most seven cells: six and what is left.
fn clipped(cells: &[String], rest: impl Fn(usize) -> String) -> Vec<slint::SharedString> {
    if cells.len() <= 7 {
        return cells.iter().map(|c| c.as_str().into()).collect();
    }
    cells[..6].iter().map(|c| c.as_str().into()).chain(std::iter::once(rest(cells.len() - 6).into())).collect()
}

/// iOS's data card: the header and the first row, and how many rows.
fn data_fields(item: &mut ArtifactItem, artifact: &Value) {
    let Some((columns, rows)) = table(artifact) else {
        // i18n: table card, note: the table could not be read
        item.data_note = tr!("Structured data unavailable").into();
        return;
    };
    let model = |cells: Vec<slint::SharedString>| slint::ModelRc::new(slint::VecModel::from(cells));
    item.head = model(clipped(&columns, |more| format!("+{more}")));
    if let Some(first) = rows.first() {
        item.first_row = model(clipped(first, |_| "…".into()));
    }
    // i18n: table card: how many rows the table has; {n} is the count
    item.rows_count = tr!("{n} row" | "{n} rows" % rows.len()).into();
    // i18n: table card, button (imperative)
    item.action = tr!("Open table").into();
}

/// A Markdown table of `rows` under `head`.
fn markdown_table(head: &[String], rows: &[Vec<String>]) -> String {
    let cell = |t: &str| t.replace('|', "\\|").replace('\n', " ");
    let line = |cells: &[String]| format!("| {} |", cells.iter().map(|c| cell(c)).collect::<Vec<_>>().join(" | "));
    let mut lines = vec![line(head), format!("|{}|", vec!["---"; head.len()].join("|"))];
    lines.extend(rows.iter().map(|r| line(r)));
    lines.join("\n")
}

/// A plan's items and subtasks, depth first.
fn plan_items(plan: &Value) -> Vec<(usize, Value)> {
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

/// iOS's plan card: items and subtasks completed against the plan's
/// total, and the first one under way.
fn plan_fields(item: &mut ArtifactItem, artifact: &Value) {
    let Some(plan) = artifact.get("plan").filter(|p| p.is_object()) else {
        item.progress_value = -1.0;
        if clarp_core::artifact_summary::plan_marker(artifact).is_some() {
            // Slim plan list row: full details hydrate on demand when opened.
            // i18n: plan card, button (imperative)
            item.action = tr!("Open plan").into();
        } else {
            // i18n: plan card, note: the plan's steps could not be read
            item.current = tr!("Plan details unavailable").into();
        }
        return;
    };
    let items = plan_items(plan);
    let done = items.iter().filter(|(_, i)| text(i, "status") == "completed").count() as i64;
    let total = match number(plan, "total_count") {
        0 => items.len() as i64,
        total => total,
    };
    item.progress_value = done as f32 / total.max(1) as f32;
    item.progress_count = format!("{done}/{total}").into();
    item.current = items.iter().find(|(_, i)| text(i, "status") == "in_progress").map(|(_, i)| text(i, "title")).unwrap_or_default().into();
    // Nothing under way but a step blocked: that step, marked.
    if item.current.is_empty() {
        if let Some((_, blocked)) = items.iter().find(|(_, i)| matches!(text(i, "status").as_str(), "blocked" | "failed")) {
            item.current = text(blocked, "title").into();
            item.current_blocked = true;
        }
    }
    // i18n: plan card, button (imperative)
    item.action = tr!("Open plan").into();
}

/// A research artifact's sources that open: titled https links (iOS shows
/// no others).
fn https_sources(artifact: &Value) -> Vec<(String, String)> {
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

/// Formats a `plan` artifact's items as editable Markdown checklist lines
/// so the inline pre-flight plan card can load and revise them cleanly.
pub fn plan_steps_markdown(app: &App, artifact_id: &str) -> String {
    let Some(artifact) = artifact(app, artifact_id) else {
        return String::new();
    };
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

/// The most goal history entries the plan viewer lists.
const HISTORY_SHOWN: usize = 50;

/// A goal's history under the plan's steps, newest first: what happened to
/// it (created, woken, checked, paused...) and when. A summary list leaves
/// it out; the viewer has it read and says so meanwhile.
fn goal_history(app: &App, id: &str, plan: &Value) -> Vec<String> {
    let Some(goal) = plan.get("goal").filter(|g| g.is_object()) else { return Vec::new() };
    // i18n: plan viewer, heading over the goal's past events (Markdown heading text)
    let mut lines = vec![String::new(), format!("## {}", tr!("Goal history")), String::new()];
    let Some(history) = goal.get("history").and_then(Value::as_array) else {
        if goal.get("history_omitted").is_none() {
            return Vec::new();
        }
        lines.push(match app.engine.borrow().artifact_hydration(id) {
            // i18n: plan viewer: the goal history did not load; {} is why
            clarp_engine::Hydration::Failed(why) => format!("*{}*", tr!("Not loaded: {}", why)),
            // i18n: plan viewer: the goal history is being read
            _ => format!("*{}*", tr!("Loading…")),
        });
        return lines;
    };
    if history.is_empty() {
        return Vec::new();
    }
    for entry in history.iter().rev().take(HISTORY_SHOWN) {
        let at = entry.get("at").and_then(Value::as_i64).and_then(chrono::DateTime::from_timestamp_millis);
        let when = at
            .map(|t| {
                let local = t.with_timezone(&chrono::Local);
                let tag = clarp_core::i18n::current();
                format!("{} {}", clarp_core::i18n::format::date_short(tag, local.date_naive()), clarp_core::i18n::format::time(tag, local.time(), clarp_core::i18n::format::Clock::H24))
            })
            .unwrap_or_default();
        let kind = text(entry, "kind").replace('_', " ");
        lines.push(format!("- {}", [when, kind].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ")));
    }
    if history.len() > HISTORY_SHOWN {
        // i18n: plan viewer, goal history: how many older events are not listed; {n} is the count
        lines.push(format!("- *{}*", tr!("{n} earlier" | "{n} earlier" % (history.len() - HISTORY_SHOWN))));
    }
    lines
}

/// The report viewer's model for an artifact without a report body:
/// what its card stands for, in full.
pub fn detail(app: &App, id: &str) -> Option<clarp_core::json::Object> {
    let artifact = app.engine.borrow().artifact_by_id(id)?;
    let card = artifact_item(&artifact);
    // Whether the body came from HTML (already read as Markdown here).
    let mut from_html = false;
    let (summary, body) = match text(&artifact, "type").as_str() {
        "plan" => {
            let plan = artifact.get("plan").filter(|p| p.is_object())?;
            let goal_summary = match plan.get("goal") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Object(obj)) => obj.get("outcome").and_then(Value::as_str).unwrap_or_default().to_owned(),
                _ => String::new(),
            };
            // i18n: plan viewer summary: steps done of all; {} is "3/5"
            let summary = [text(plan, "title"), goal_summary, tr!("{} done", card.progress_count)]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            // A table: one row per item and subtask, the state beside it.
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
                let state = if detail.is_empty() { state } else { format!("{state} · *{}*", cell(detail)) };
                rows.push(format!("| {indent}{mark} {} | {state} |", cell(text(&i, "title"))));
            }
            let mut lines = rows;
            lines.extend(goal_history(app, id, plan));
            (summary, lines.join("\n"))
        }
        "research" => {
            // The body as the Host's report (HTML sanitized, read as
            // Markdown), then the sources as links.
            let report = app.engine.borrow().report_for_artifact(id).unwrap_or_default();
            let body = clarp_core::json::string(&report, "body");
            from_html = clarp_core::json::boolean(&report, "isHtml");
            let mut markdown = if from_html { crate::updates_view::html_markdown(&body) } else { body };
            let sources = https_sources(&artifact);
            if !sources.is_empty() {
                let escape = |t: &str| t.replace('[', "\\[").replace(']', "\\]");
                let list: Vec<String> = sources.iter().map(|(title, url)| format!("- [{}]({url})", escape(title))).collect();
                // i18n: research viewer, heading over the list of sources (Markdown heading text)
                markdown = format!("{markdown}\n\n## {}\n\n{}", tr!("Sources"), list.join("\n"));
            }
            (text(&artifact, "summary"), markdown)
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
                .filter_map(|(label, key)| Some(text(&artifact, key)).filter(|v| !v.is_empty()).map(|v| vec![label.clone(), v]))
                .collect();
            let mut parts = Vec::new();
            if !facts.is_empty() {
                // i18n: release viewer, table header over the release's facts (noun: a software release, not the verb)
                parts.push(markdown_table(&[tr!("noun" => "Release"), card.title.to_string()], &facts));
            }
            let notes = text(&artifact, "content");
            if !notes.trim().is_empty() {
                parts.push(notes);
            }
            let source = text(&artifact, "source_url");
            if source.starts_with("https://") {
                // i18n: release viewer, link to the release's source page (imperative)
                parts.push(format!("[{}]({source})", tr!("Open source")));
            }
            let build = text(&artifact, "build");
            // i18n: release viewer summary: the revision, then its build; {0} the revision, {1} the build number
            (if build.is_empty() { card.revision.to_string() } else { tr!("{0} · build {1}", card.revision, build) }, parts.join("\n\n"))
        }
        "code_change" => {
            let commit = text(&artifact, "commit");
            let summary = if commit.is_empty() { card.repo.to_string() } else { format!("{} · {commit}", card.repo) };
            let mut parts = Vec::new();
            let stats = [card.files.to_string(), card.additions.to_string(), card.deletions.to_string()].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>();
            if !stats.is_empty() {
                parts.push(stats.join(" · "));
            }
            let diff = text(&artifact, "diff");
            if !diff.is_empty() {
                parts.push(format!("```diff\n{}\n```", diff.trim_end()));
            }
            let source = text(&artifact, "source_url");
            if source.starts_with("https://") {
                // i18n: code change viewer, link to the change's source page (imperative)
                parts.push(format!("[{}]({source})", tr!("Open source")));
            }
            (summary, parts.join("\n\n"))
        }
        "data" => {
            let (columns, rows) = table(&artifact)?;
            let mut parts = Vec::new();
            // The chart as bars: the first 30 categories, scaled to the largest.
            let chart = artifact.get("chart").cloned().unwrap_or(Value::Null);
            let at = |key: &str, fallback: usize| columns.iter().position(|c| *c == text(&chart, key)).unwrap_or(fallback);
            if matches!(text(&chart, "kind").as_str(), "bar" | "line") {
                let (category, value) = (at("category_column", 0), at("value_column", 1));
                let points: Vec<(String, f64)> = rows.iter().take(30).filter_map(|r| Some((r.get(category)?.clone(), r.get(value)?.parse::<f64>().ok()?))).collect();
                let top = points.iter().map(|(_, v)| v.abs()).fold(0.0, f64::max).max(f64::MIN_POSITIVE);
                let bars: Vec<Vec<String>> =
                    points.iter().map(|(c, v)| vec![c.clone(), format!("{} {v}", "━".repeat(((v.abs() / top) * 24.0).round() as usize))]).collect();
                if !bars.is_empty() {
                    parts.push(markdown_table(&[columns[category].clone(), columns.get(value).cloned().unwrap_or_default()], &bars));
                }
            }
            // The grid, as iOS caps it: 500 rows.
            parts.push(markdown_table(&columns, &rows[..rows.len().min(500)]));
            // i18n: table viewer summary: rows, then how many columns; {n} is the column count
            let columns_said = tr!("{n} column" | "{n} columns" % columns.len());
            (format!("{} · {}", card.rows_count, columns_said), parts.join("\n\n"))
        }
        _ => return None,
    };
    serde_json::json!({"artifact_id": id, "title": card.title.as_str(), "summary": summary, "type": card.kind.as_str(), "isHtml": from_html, "converted": true, "kind": card.label.as_str(), "body": body})
        .as_object()
        .cloned()
}

/// iOS `isHTMLReport`: read-only, or an answer schema that asks nothing.
fn is_report(artifact: &Value) -> bool {
    if artifact.get("read_only").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let schema = artifact.get("answer_schema").cloned().unwrap_or(Value::Null);
    let fields = schema.get("properties").and_then(Value::as_object).map(|p| p.len());
    fields == Some(0) || (fields.is_none() && schema.get("additionalProperties") == Some(&Value::Bool(false)))
}

/// Where a card was when it last reported.

/// A countdown's target on the cards' clock, and its date in the target's
/// own offset (the Host requires one) with the zone it names.
fn countdown_fields(item: &mut ArtifactItem, artifact: &Value, status: &str) {
    if status == "cancelled" {
        // i18n: countdown card, note: the countdown was cancelled (past participle)
        item.countdown_note = tr!("countdown" => "Cancelled").into();
        item.countdown_cancelled = true;
        return;
    }
    let Ok(target) = chrono::DateTime::parse_from_rfc3339(&text(artifact, "target_at")) else {
        // i18n: countdown card, note: its target time cannot be read
        item.countdown_note = tr!("Countdown unavailable").into();
        return;
    };
    let zone = text(artifact, "time_zone");
    item.countdown_set = true;
    item.countdown_at = (target.timestamp() - epoch()).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let tag = clarp_core::i18n::current();
    let (day, at) = (clarp_core::i18n::format::date(tag, target.date_naive()), clarp_core::i18n::format::time(tag, target.time(), clarp_core::i18n::format::Clock::H24));
    // i18n: countdown card, the target as a date and time ("Nov 26, 2026 at 14:05"); {0} is the date, {1} the time
    let when = tr!("{0} at {1}", day, at);
    item.countdown_line = format!("{} · {}", when, if zone.is_empty() { "UTC" } else { &zone }).into();
}

/// The bridge's clock and callbacks.
pub fn bind(window: &AppWindow) {
    let bridge = window.global::<ArtifactBridge>();
    bridge.on_countdown_phase(|target, now| countdown(i64::from(target), i64::from(now)).0.into());
    bridge.on_countdown_clock(|target, now| countdown(i64::from(target), i64::from(now)).1.into());
    bridge.on_media_position(|played, started, now| {
        let seconds = played + if started >= 0 { (now - started).max(0) } else { 0 };
        format!("{}:{:02}", seconds / 60, seconds % 60).into()
    });
    bridge.set_now(clock_now());
    bridge.on_link_clicked(|url| crate::open_link(&url));
    bridge.on_hint(|id, action| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            hint_clicked(&app, &window, &id, &action);
        }
    });
    bridge.on_image_clicked(|key, index| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open_image(&app, &window, &key, index);
        }
    });
    bridge.on_reader_moved(|| {
        SEEK.with(|s| s.borrow_mut().take());
    });
    bridge.on_card_shown(|id, x, top, width, height, view_top, view_bottom| card_shown(&id, x, top, width, height, view_top, view_bottom));
    bridge.on_choose(|id, index| {
        if let Some(app) = crate::app() {
            choose(&app, &id, index);
        }
    });
    bridge.on_send(|id| {
        if let Some(app) = crate::app() {
            send(&app, &id);
        }
    });
    bridge.on_draft_edited(|id, text| {
        if let Some(app) = crate::app() {
            app.artifact_drafts.borrow_mut().insert(id.to_string(), text.to_string());
        }
    });
    bridge.on_editing_changed(|id, editing| {
        if let Some(app) = crate::app() {
            if !editing && *app.artifact_editing.borrow() == id.as_str() {
                // Left without sending: the field stays with its draft, but
                // no longer takes the keyboard (the card updates in place).
                app.artifact_editing.borrow_mut().clear();
                app.refresh(&[Change::Updates]);
            }
        }
    });
    bridge.on_discard(|id| {
        if let Some(app) = crate::app() {
            discard(&app, &id);
        }
    });
    bridge.on_open(|id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open(&app, &window, &id);
        }
    });
    wake_tracking();
}

/// Starts or stops the 500 ms artifact clock timer on demand so idle chats with
/// no live countdowns, playing media cards, or active keyboard card cursor
/// incur zero timer wakeups and zero `MessageRow` scans.
pub fn sync_clock(app: &App) {
    let active = needs_clock(app) || !app.artifact_cursor.borrow().is_empty();
    CLOCK.with(|clock| {
        let mut slot = clock.borrow_mut();
        match (active, slot.is_some()) {
            (true, false) => {
                let timer = slint::Timer::default();
                timer.start(slint::TimerMode::Repeated, Duration::from_millis(500), || {
                    let (Some(window), Some(app)) = (crate::window(), crate::app()) else { return };
                    let want_clock = needs_clock(&app);
                    if want_clock {
                        let bridge = window.global::<ArtifactBridge>();
                        let now = clock_now();
                        if bridge.get_now() != now {
                            bridge.set_now(now);
                        }
                    }
                    // A selected card scrolled away is no longer selected.
                    let cursor = app.artifact_cursor.borrow().clone();
                    if !cursor.is_empty() && selected(&app).is_none() && app.artifact_editing.borrow().is_empty() && !seeking() {
                        app.artifact_cursor.borrow_mut().clear();
                        app.refresh(&[Change::Updates]);
                        crate::commands::show_hints(&app, &window);
                    }
                    if !want_clock && app.artifact_cursor.borrow().is_empty() {
                        CLOCK.with(|c| {
                            c.borrow_mut().take();
                        });
                    }
                });
                *slot = Some(timer);
            }
            (false, true) => {
                *slot = None;
            }
            _ => {}
        }
    });
}

/// How long card-position tracking stays active after the last scroll, resize,
/// row change, or seek before stopping its 150 ms timers while idle.
const TRACK_WINDOW: Duration = Duration::from_millis(1500);

/// Enables the 150 ms card-position timers for [`TRACK_WINDOW`] so on-screen
/// card geometry stays fresh during activity and stops completely while idle.
/// Coalesces rapid scroll-frame wakes into a single active stop timer so
/// scrolling never churns `slint::Timer` instances.
pub fn wake_tracking() {
    let deadline = Instant::now() + TRACK_WINDOW;
    TRACK_UNTIL.with(|u| u.set(Some(deadline)));
    if TRACK_STOP.with(|slot| slot.borrow().is_some()) {
        return;
    }
    if let Some(window) = crate::window() {
        let bridge = window.global::<ArtifactBridge>();
        if !bridge.get_tracking_cards() {
            bridge.set_tracking_cards(true);
        }
    }
    arm_tracking_stop(TRACK_WINDOW);
}

fn arm_tracking_stop(wait: Duration) {
    TRACK_STOP.with(|slot| {
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::SingleShot, wait, || {
            if seeking() {
                TRACK_UNTIL.with(|u| u.set(Some(Instant::now() + TRACK_WINDOW)));
                arm_tracking_stop(TRACK_WINDOW);
                return;
            }
            if let Some(until) = TRACK_UNTIL.with(std::cell::Cell::get) {
                let now = Instant::now();
                if now < until {
                    arm_tracking_stop(until - now);
                    return;
                }
            }
            TRACK_UNTIL.with(|u| u.set(None));
            TRACK_STOP.with(|s| {
                s.borrow_mut().take();
            });
            if let Some(window) = crate::window() {
                window.global::<ArtifactBridge>().set_tracking_cards(false);
            }
        });
        *slot.borrow_mut() = Some(timer);
    });
}

/// Whether any open pane currently displays a live countdown or playing media
/// card that reads `ArtifactBridge.now`. O(1) via cached `PaneState` flags.
fn needs_clock(app: &App) -> bool {
    let Ok(panes) = app.pane_state.try_borrow() else { return true };
    panes.iter().any(|pane| pane.is_shown() && pane.has_clock_artifact)
}

thread_local! {
    static CLOCK: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
    static TRACK_STOP: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
    static TRACK_UNTIL: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

