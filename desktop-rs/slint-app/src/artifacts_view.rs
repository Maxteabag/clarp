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
const POSTER_SIDE: u32 = 960;

thread_local! {
    /// Decoded video posters cached by artifact id (bounded LRU).
    static POSTERS: std::cell::RefCell<crate::model_sync::LruCache<String, slint::Image>> =
        std::cell::RefCell::new(crate::model_sync::LruCache::new(64));
    /// Video poster ids currently decoding on the blocking pool.
    static DECODING_POSTERS: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::default();
    /// Fetches in flight: (artifact, purpose), and for "open" the file name.
    static FETCHING: std::cell::RefCell<std::collections::HashMap<(String, String), String>> = std::cell::RefCell::default();
}

/// Decodes and downscales a video poster off the UI thread.
fn decode_poster_pixels(bytes: &[u8]) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>, String> {
    let decoded = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let decoded = if decoded.width().max(decoded.height()) > POSTER_SIDE {
        decoded.thumbnail(POSTER_SIDE, POSTER_SIDE)
    } else {
        decoded
    };
    let rgba = decoded.into_rgba8();
    Ok(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height()))
}

/// Before a chat's cards are drawn: asks for posters not yet fetched, and
/// takes what has arrived (posters decoded off the UI thread, files saved and opened).
pub fn settle_downloads(app: &App, session: &str) {
    settle_pictures(app);
    let mut posters_to_fetch: Vec<(String, String)> = Vec::new();
    app.engine.borrow().for_each_session_artifact(session, |artifact| {
        if artifact.get("type").and_then(Value::as_str) != Some("video") {
            return;
        }
        let Some(id) = artifact.get("artifact_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return;
        };
        let Some(poster) = artifact.get("thumbnail_url").and_then(Value::as_str).filter(|s| host_path(s).is_some()) else {
            return;
        };
        let wanted = POSTERS.with(|p| !p.borrow().contains_key(id))
            && !FETCHING.with(|f| f.borrow().iter().any(|((k_id, k_purpose), _)| k_id == id && k_purpose == "poster"))
            && !DECODING_POSTERS.with(|d| d.borrow().contains(id));
        if wanted {
            posters_to_fetch.push((id.to_owned(), poster.to_owned()));
        }
    });
    for (id, poster) in posters_to_fetch {
        FETCHING.with(|f| f.borrow_mut().insert((id.clone(), "poster".to_owned()), String::new()));
        app.engine.borrow_mut().fetch_artifact_bytes(&id, "poster", &poster);
    }
    let pending: Vec<((String, String), String)> = FETCHING.with(|f| f.borrow().iter().map(|(k, v)| (k.clone(), v.clone())).collect());
    for ((id, purpose), name) in pending {
        let Some(result) = app.engine.borrow_mut().take_artifact_bytes(&id, &purpose) else { continue };
        FETCHING.with(|f| f.borrow_mut().remove(&(id.clone(), purpose.clone())));
        match (purpose.as_str(), result) {
            ("poster", Ok(bytes)) => {
                if DECODING_POSTERS.with(|d| d.borrow_mut().insert(id.clone())) {
                    let poster_id = id.clone();
                    crate::platform::runtime::handle().spawn_blocking(move || {
                        let decoded = decode_poster_pixels(&bytes);
                        give_back_freed_memory();
                        let landed = slint::invoke_from_event_loop(move || {
                            DECODING_POSTERS.with(|d| d.borrow_mut().remove(&poster_id));
                            match decoded {
                                Ok(buffer) => {
                                    POSTERS.with(|p| p.borrow_mut().insert(poster_id, slint::Image::from_rgba8(buffer)));
                                    if let Some(app) = crate::app() {
                                        app.refresh(&[Change::Updates]);
                                    }
                                }
                                Err(error) => eprintln!("clarp-slint: the poster for {poster_id} is not an image: {error}"),
                            }
                        });
                        if let Err(error) = landed {
                            eprintln!("clarp-slint: dropped a decoded poster: {error}");
                        }
                    });
                }
            }
            ("poster", Err(error)) => eprintln!("clarp-slint: no poster for {id}: {error}"),
            (_, Ok(bytes)) => {
                let said = match save_and_open(&id, &name, &bytes) {
                    Ok(()) => if purpose == "video" {
                        // i18n: artifact card status after opening a video in the computer's player
                        tr!("Opened in your video player")
                    } else {
                        // i18n: artifact card status after opening its file (past participle)
                        tr!("artifact" => "Opened")
                    },
                    // i18n: artifact card status: the file could not be opened; {} is the reason
                    Err(error) => tr!("Couldn't open it: {}", error),
                };
                app.engine.borrow_mut().set_artifact_status(&id, &said);
            }
            // i18n: artifact card status: the file could not be downloaded from the Host; {} is the reason
            (_, Err(error)) => app.engine.borrow_mut().set_artifact_status(&id, &tr!("Couldn't download it: {}", error)),
        }
    }
}

/// Saves a downloaded artifact under the cache (its own folder, its file's
/// own name) and opens it with the desktop's app for it; checks record it
/// to `CLARP_TEST_OPEN_URL` instead.
fn save_and_open(id: &str, name: &str, bytes: &[u8]) -> Result<(), String> {
    // i18n: artifact card status after "Couldn't open it:": this computer has no cache folder (lowercase)
    let root = clarp_core::media::cache_dir().ok_or_else(|| tr!("no cache folder"))?;
    let safe = |s: &str| s.chars().map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') { c } else { '_' }).collect::<String>();
    let file = std::path::Path::new(name).file_name().map(|n| safe(&n.to_string_lossy())).filter(|n| !n.is_empty() && n != "." && n != "..").unwrap_or_else(|| "artifact".into());
    let folder = root.join("artifacts").join(safe(id));
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let path = folder.join(file);
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(record) = std::env::var_os("CLARP_TEST_OPEN_URL").filter(|p| !p.is_empty()) {
        use std::io::Write;
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(record).map_err(|e| e.to_string())?;
        return writeln!(log, "file://{}", path.display()).map_err(|e| e.to_string());
    }
    crate::platform::opener::open(&path.to_string_lossy(), false);
    Ok(())
}

/// Opens an already-cached local artifact file in the system's external app.
/// Only called on explicit user request (never during Next/Prev navigation).
pub(crate) fn open_cached_file_externally(path: &std::path::Path) -> Result<(), String> {
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(record) = std::env::var_os("CLARP_TEST_OPEN_URL").filter(|p| !p.is_empty()) {
        use std::io::Write;
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(record).map_err(|e| e.to_string())?;
        return writeln!(log, "file://{}", path.display()).map_err(|e| e.to_string());
    }
    crate::platform::opener::open(&path.to_string_lossy(), false);
    Ok(())
}

/// Explicitly opens a file/video/directory/workflow artifact outside the side
/// panel when the user clicks "Open in external app".
pub(crate) fn open_artifact_externally(app: &App, id: &str) {
    let Some(artifact) = artifact(app, id) else { return };
    match text(&artifact, "type").as_str() {
        "file" => download(app, &artifact, "file"),
        "video" => download(app, &artifact, "video"),
        "directory" => open_directory(app, &artifact),
        "workflow_run" => crate::open_link(&text(&artifact, "run_url")),
        _ => {
            let _ = open_in_browser(app, id);
        }
    }
}

/// Downloads an artifact's file from the Host to open it.
fn download(app: &App, artifact: &Value, purpose: &str) {
    let id = text(artifact, "artifact_id");
    let url = text(artifact, "url");
    let Some(path) = host_path(&url) else {
        eprintln!("clarp-slint: not downloading {url}: only the Host's media is fetched");
        return;
    };
    let key = (id.clone(), purpose.to_owned());
    if FETCHING.with(|f| f.borrow().contains_key(&key)) {
        return;
    }
    let name = [text(artifact, "file_name"), text(artifact, "title")].into_iter().find(|n| !n.is_empty()).unwrap_or_default();
    FETCHING.with(|f| f.borrow_mut().insert(key, name));
    // i18n: artifact card status while its file downloads from the Host
    app.engine.borrow_mut().set_artifact_status(&id, &tr!("Downloading…"));
    app.engine.borrow_mut().fetch_artifact_bytes(&id, purpose, path);
}

/// A directory's path stays under its root: relative, no "..".
fn relative_ok(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.starts_with('~') && std::path::Path::new(path).components().all(|c| matches!(c, std::path::Component::Normal(_)))
}

/// Opens a directory artifact's folder in the file manager when this
/// desktop shares the Host's files (iOS opens its own file explorer at
/// "@root/path"); else the card says where it is on the Host.
fn open_directory(app: &App, artifact: &Value) {
    let id = text(artifact, "artifact_id");
    let relative = text(artifact, "relative_path");
    if !relative_ok(&relative) {
        return;
    }
    let session = text(artifact, "session");
    let base = match text(artifact, "root").as_str() {
        "home" => std::env::var_os("HOME").map(std::path::PathBuf::from),
        _ => app.engine.borrow().roster().find(&session).map(|a| std::path::PathBuf::from(&a.working_directory)).filter(|p| !p.as_os_str().is_empty()),
    };
    let shared = app.engine.borrow().shared_filesystem();
    // Resolved, it must still be under its root: a link inside the folder
    // does not lead out of it.
    let root = base.as_ref().and_then(|b| std::fs::canonicalize(b).ok());
    let local = base
        .as_ref()
        .map(|b| b.join(&relative))
        .filter(|_| shared)
        .and_then(|p| std::fs::canonicalize(p).ok())
        .filter(|p| p.is_dir() && root.as_ref().is_some_and(|r| p.starts_with(r)));
    let Some(folder) = local else {
        // i18n: folder card status, in place of the agent's working folder in a path ("On the Host: the agent's folder/docs")
        let root = if text(artifact, "root") == "home" { "~".to_owned() } else { tr!("the agent's folder") };
        // i18n: folder card status: the folder is only on the Host; {0} is its root ("~" or the agent's folder), {1} the path under it
        app.engine.borrow_mut().set_artifact_status(&id, &tr!("On the Host: {0}/{1}", root, relative));
        return;
    };
    match url::Url::from_file_path(&folder) {
        Ok(url) => {
            crate::profile_view::open_file_url(url.as_str());
            app.engine.borrow_mut().set_artifact_status(&id, "");
        }
        Err(()) => eprintln!("clarp-slint: cannot open {}", folder.display()),
    }
}

// ---- images in messages

/// How a message's image is going, by its Host path.
#[derive(Clone)]
enum Picture {
    Loading,
    Loaded {
        image: slint::Image,
        /// Longest-side pixel cap this entry was decoded at.
        max_side: u32,
        /// Whether the source was larger than `max_side` (so opening the
        /// lightbox can upgrade it to `PICTURE_SIDE`).
        downscaled: bool,
        /// Decoded RGBA pixel footprint in bytes for LRU byte-budget eviction.
        bytes: usize,
    },
    /// It could not be fetched or shown. With the Host's live epoch at the
    /// time, it is fetched again once that Host has been live since (it
    /// was out of reach); without one (not an image) never.
    Failed(Option<u64>),
}

impl Picture {
    fn bytes(&self) -> usize {
        match self {
            Picture::Loaded { bytes, .. } => *bytes,
            Picture::Loading | Picture::Failed(_) => 0,
        }
    }
}

/// Host endpoint and image path. Different Hosts may use the same asset id.
type PictureKey = (String, String);

/// Maximum decoded chat pictures kept in memory (bounded by both entry count
/// and total RGBA pixel bytes; in-flight `Picture::Loading` entries are never
/// evicted).
const PICTURES_CAP: usize = 64;
const PICTURES_MAX_BYTES: usize = 32 * 1024 * 1024;

thread_local! {
    static PICTURES: std::cell::RefCell<crate::model_sync::LruCache<PictureKey, Picture>> =
        std::cell::RefCell::new(crate::model_sync::LruCache::new(PICTURES_CAP));
    static PICTURE_REQUESTS: std::cell::RefCell<std::collections::HashMap<PictureKey, (TranscriptImageRequest, Option<u64>, u32)>> = std::cell::RefCell::default();
    /// Bumped whenever a picture lands, so rows with images are drawn again.
    static PICTURES_LANDED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn settle_pictures(app: &App) {
    let mut engine = app.engine.borrow_mut();
    // Failed while its Host was out of reach, and that Host has been live
    // since: forgotten, so its rows ask for it again (once per return).
    let retried = PICTURES.with(|pictures| {
        let mut pictures = pictures.borrow_mut();
        let before = pictures.len();
        pictures.retain(|key, picture| match picture {
            Picture::Failed(Some(failed_at)) => engine.live_epoch(&key.0).is_none_or(|now| now == *failed_at),
            _ => true,
        });
        before != pictures.len()
    });
    if retried {
        PICTURES_LANDED.with(|landed| landed.set(landed.get() + 1));
    }
    PICTURE_REQUESTS.with(|requests| requests.borrow_mut().retain(|key, (request, epoch, max_side)| {
        let cap = *max_side;
        match engine.take_transcript_image(request) {
            TranscriptImageReply::Pending => return true,
            TranscriptImageReply::Abandoned => {
                let removed = PICTURES.with(|pictures| {
                    let mut pictures = pictures.borrow_mut();
                    if matches!(pictures.get(key), Some(Picture::Loading)) {
                        pictures.remove(key);
                        true
                    } else {
                        false
                    }
                });
                if removed {
                    PICTURES_LANDED.with(|landed| landed.set(landed.get() + 1));
                }
            }
            TranscriptImageReply::Received(Ok(bytes)) if picture_is_small(&bytes) => {
                let _ = store_picture(key.clone(), picture_pixels_capped(&bytes, cap), cap, None);
            }
            TranscriptImageReply::Received(Ok(bytes)) => decode_picture_later(key.clone(), bytes, cap),
            TranscriptImageReply::Received(Err(error)) => {
                let _ = store_picture(key.clone(), Err(error), cap, *epoch);
            }
        }
        false
    }));
}

/// The longest side a full-screen lightbox picture is kept at, in pixels.
const PICTURE_SIDE: u32 = 2048;

/// Display-sized longest side for inline single chat images (480×270 logical,
/// 2× HiDPI = 960 px) and gallery tiles (150×120 logical, 2.5× = 400 px).
/// Downsampling off the UI thread to actual display pixels cuts 4K gallery RAM
/// by >18× and eliminates software-renderer downscale stalls on the UI thread.
const INLINE_PICTURE_SIDE: u32 = 960;
const GALLERY_TILE_SIDE: u32 = 400;

/// Pictures up to this many pixels (a 1280×800 screenshot) decode on the UI
/// thread: a few milliseconds, and the row is drawn with them.
const SMALL_PICTURE: u64 = 1280 * 800;

fn picture_is_small(bytes: &[u8]) -> bool {
    image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .is_some_and(|(width, height)| u64::from(width) * u64::from(height) <= SMALL_PICTURE)
}

/// One picture decodes at a time: a 4K one needs ~25 MB while it is made,
/// and six landing together held 300 MB at once.
static DECODING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Decodes a chat picture off the UI thread at `max_side`; it lands in
/// `picture_landed`.
fn decode_picture_later(key: PictureKey, bytes: Vec<u8>, max_side: u32) {
    crate::platform::runtime::handle().spawn_blocking(move || {
        let pixels = {
            let _one = DECODING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let pixels = picture_pixels_capped(&bytes, max_side);
            drop(bytes);
            give_back_freed_memory();
            pixels
        };
        if let Err(error) = slint::invoke_from_event_loop(move || picture_landed(key, pixels, max_side)) {
            eprintln!("clarp-slint: dropped a decoded picture: {error}");
        }
    });
}

/// Returns the decode's freed buffers to the system: glibc keeps freed
/// memory in its arenas, so the RSS stayed at the peak.
pub(crate) fn give_back_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases free heap pages.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Drops decoded video posters and completed chat picture caches when the
/// window is hidden or occluded (in-flight `Picture::Loading` entries stay).
pub(crate) fn trim_caches() {
    POSTERS.with(|posters| posters.borrow_mut().clear());
    PICTURES.with(|pictures| {
        pictures.borrow_mut().retain(|_, picture| matches!(picture, Picture::Loading));
    });
}

/// A picture's pixels, at most `max_side` on its longest side, plus whether
/// the source was downscaled.
fn picture_pixels_capped(
    bytes: &[u8],
    max_side: u32,
) -> Result<(slint::SharedPixelBuffer<slint::Rgba8Pixel>, bool), String> {
    let decoded = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let downscaled = decoded.width().max(decoded.height()) > max_side;
    let decoded = if downscaled { decoded.thumbnail(max_side, max_side) } else { decoded };
    let rgba = decoded.into_rgba8();
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
    drop(rgba);
    Ok((buffer, downscaled))
}

/// A picture's pixels, at most `PICTURE_SIDE` on its longest side, made
/// with one copy beyond the decode.
#[cfg(test)]
fn picture_pixels(bytes: &[u8]) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>, String> {
    picture_pixels_capped(bytes, PICTURE_SIDE).map(|(pixels, _)| pixels)
}

/// A picture decoded off the UI thread: stored, and matching panes / lightbox
/// patched in place without rebuilding the sidebar or re-presenting transcripts.
fn picture_landed(
    key: PictureKey,
    pixels: Result<(slint::SharedPixelBuffer<slint::Rgba8Pixel>, bool), String>,
    max_side: u32,
) {
    let (loaded, failed) = store_picture(key.clone(), pixels, max_side, None);
    if let Some(app) = crate::app() {
        app.refresh_picture_panes(&key.0, &key.1, loaded, failed);
    }
}

/// `epoch`: the Host's live epoch when a fetch failed (None when the bytes
/// arrived but are no picture). Returns `(loaded_image, failed)` for in-place
/// pane patching.
fn store_picture(
    key: PictureKey,
    pixels: Result<(slint::SharedPixelBuffer<slint::Rgba8Pixel>, bool), String>,
    max_side: u32,
    epoch: Option<u64>,
) -> (Option<slint::Image>, bool) {
    let (entry, outcome) = match pixels {
        Ok((pixels, downscaled)) => {
            let bytes = pixels.width() as usize * pixels.height() as usize * 4;
            let image = slint::Image::from_rgba8(pixels);
            (
                Some(Picture::Loaded { image: image.clone(), max_side, downscaled, bytes }),
                (Some(image), false),
            )
        }
        Err(error) => {
            eprintln!("clarp-slint: could not show {} at {}: {error}", key.1, key.0);
            (Some(Picture::Failed(epoch)), (None, true))
        }
    };
    let final_outcome = PICTURES.with(|p| {
        let mut cache = p.borrow_mut();
        // Never overwrite an already-loaded higher-resolution picture with a
        // smaller thumbnail or a transient upgrade error.
        if let Some(Picture::Loaded { image, max_side: existing, .. }) = cache.get(&key) {
            match &entry {
                Some(Picture::Loaded { max_side: next, .. }) if *next < *existing => {
                    return (Some(image.clone()), false);
                }
                Some(Picture::Failed(_)) => {
                    return (Some(image.clone()), false);
                }
                _ => {}
            }
        }
        if let Some(picture) = entry {
            cache.insert_with_evict(key.clone(), picture, |pic| !matches!(pic, Picture::Loading));
            cache.evict_to_budget(PICTURES_MAX_BYTES, &key, Picture::bytes, |pic| {
                !matches!(pic, Picture::Loading)
            });
        }
        outcome
    });
    PICTURES_LANDED.with(|l| l.set(l.get() + 1));
    final_outcome
}

/// Whether `reference` on `host` resolves to `path` (for O(1) in-place image
/// patching when a decoded picture lands).
pub(crate) fn matches_media_path(reference: &str, host: &str, path: &str) -> bool {
    media_path(reference, Some(host)).as_deref() == Some(path)
}

/// The chat Host's media path, from a native reference or same-origin URL.
fn media_path(reference: &str, host: Option<&str>) -> Option<String> {
    if let Some(asset) = clarp_core::media::media_asset_id(reference) {
        return Some(format!("/media/{asset}"));
    }
    if reference.starts_with("/media/") {
        return Some(reference.to_owned());
    }
    if reference.starts_with("media/") {
        return Some(format!("/{reference}"));
    }
    let base = clarp_core::endpoint::normalize_base(url::Url::parse(host?).ok()?);
    let url = url::Url::parse(reference).ok()?;
    let root = clarp_core::endpoint::resolve(&base, "/media/")?;
    let asset = url.path().strip_prefix(root.path())?;
    if !clarp_core::endpoint::same_origin(&url, &base) || asset.is_empty() {
        return None;
    }
    let path = format!("/media/{asset}");
    Some(match url.query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    })
}

/// The `![alt](url)` references a paragraph consists of, or None when it
/// holds anything else.
fn image_lines(paragraph: &str) -> Option<Vec<(String, String)>> {
    let mut found = Vec::new();
    for line in paragraph.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let rest = line.strip_prefix("![")?;
        let (alt, rest) = rest.split_once("](")?;
        let url = rest.strip_suffix(')')?;
        if url.contains(char::is_whitespace) {
            return None;
        }
        found.push((alt.to_owned(), url.to_owned()));
    }
    (!found.is_empty()).then_some(found)
}

/// Queues an asynchronous higher-resolution decode for `key` if a larger
/// `max_side` is needed than what is currently in flight.
fn queue_picture_fetch(app: &App, session: &str, key: PictureKey, max_side: u32, insert_loading: bool) {
    let already_pending = PICTURE_REQUESTS.with(|requests| {
        if let Some((_, _, pending_side)) = requests.borrow_mut().get_mut(&key) {
            *pending_side = (*pending_side).max(max_side);
            true
        } else {
            false
        }
    });
    if already_pending {
        return;
    }
    let request = {
        let mut engine = app.engine.borrow_mut();
        let epoch = engine.live_epoch(&key.0);
        engine.fetch_transcript_image(session, &key.0, &key.1).map(|request| (request, epoch, max_side))
    };
    if let Some(request) = request {
        if insert_loading {
            PICTURES.with(|p| {
                p.borrow_mut().insert_with_evict(
                    key.clone(),
                    Picture::Loading,
                    |pic| !matches!(pic, Picture::Loading),
                );
            });
        }
        PICTURE_REQUESTS.with(|f| f.borrow_mut().insert(key, request));
    }
}

/// When the full-screen lightbox opens on a thumbnail that was downscaled for
/// inline/gallery display, upgrades it asynchronously to `PICTURE_SIDE`.
fn upgrade_picture_for_lightbox(app: &App, session: &str, host: &str, reference: &str) {
    let Some(path) = media_path(reference, Some(host)) else { return };
    let key = (host.to_owned(), path);
    let needs_upgrade = PICTURES.with(|p| {
        matches!(
            p.borrow_mut().get(&key),
            Some(Picture::Loaded { max_side, downscaled: true, .. }) if *max_side < PICTURE_SIDE
        )
    });
    if needs_upgrade {
        queue_picture_fetch(app, session, key, PICTURE_SIDE, false);
    }
}

/// A message's image (fetched once from the Host, with the app's token).
fn message_image(alt: &str, reference: &str, session: &str, host: Option<&str>, max_side: u32) -> crate::MessageImage {
    let mut image = crate::MessageImage { url: reference.into(), alt: alt.into(), ..crate::MessageImage::default() };
    let Some(path) = media_path(reference, host) else {
        image.failed = true;
        image.foreign = true;
        return image;
    };
    let Some(host) = host else { return image };
    let key = (host.to_owned(), path);
    let state = PICTURES.with(|p| p.borrow_mut().get_cloned(&key));
    match state {
        Some(Picture::Loaded { image: picture, max_side: loaded_side, downscaled, .. }) => {
            image.image = picture;
            image.loaded = true;
            if downscaled && max_side > loaded_side && let Some(app) = crate::app() {
                queue_picture_fetch(&app, session, key, max_side, false);
            }
        }
        Some(Picture::Failed(_)) => image.failed = true,
        Some(Picture::Loading) => {
            PICTURE_REQUESTS.with(|requests| {
                if let Some((_, _, pending_side)) = requests.borrow_mut().get_mut(&key) {
                    *pending_side = (*pending_side).max(max_side);
                }
            });
        }
        None => {
            if let Some(app) = crate::app() {
                queue_picture_fetch(&app, session, key, max_side, true);
            }
        }
    }
    image
}

fn images_block(images: Vec<crate::MessageImage>, gallery: bool) -> crate::MessageBlock {
    crate::MessageBlock { kind: "images".into(), images: slint::ModelRc::new(slint::VecModel::from(images)), gallery, ..crate::MessageBlock::default() }
}

/// A message block as the transcript draws it: a paragraph of image
/// references becomes an image (a single one) or a gallery, and a
/// clarp-gallery fence a gallery (iOS's MarkdownParser).
pub fn with_images(block: &clarp_engine::blocks::Block, literal: bool, session: &str, host: Option<&str>) -> Vec<crate::MessageBlock> {
    use clarp_engine::blocks::Block;
    match block {
        Block::Code { language, text } if !literal && matches!(language.as_str(), "clarp-gallery" | "gallery") => {
            match image_lines(text) {
                Some(found) => vec![images_block(
                    found.iter().map(|(a, u)| message_image(a, u, session, host, GALLERY_TILE_SIDE)).collect(),
                    true,
                )],
                None => vec![crate::view::message_block(block, literal)],
            }
        }
        Block::Prose(markdown) if !literal && markdown.contains("![") => {
            let mut out = Vec::new();
            let mut prose: Vec<&str> = Vec::new();
            for paragraph in markdown.split("\n\n") {
                match image_lines(paragraph) {
                    Some(found) => {
                        if !prose.is_empty() {
                            out.push(crate::view::message_block(&Block::Prose(prose.join("\n\n")), literal));
                            prose.clear();
                        }
                        let gallery = found.len() > 1;
                        let max_side = if gallery { GALLERY_TILE_SIDE } else { INLINE_PICTURE_SIDE };
                        out.push(images_block(
                            found.iter().map(|(a, u)| message_image(a, u, session, host, max_side)).collect(),
                            gallery,
                        ));
                    }
                    None => prose.push(paragraph),
                }
            }
            if !prose.is_empty() {
                out.push(crate::view::message_block(&Block::Prose(prose.join("\n\n")), literal));
            }
            out
        }
        _ => vec![crate::view::message_block(block, literal)],
    }
}

/// What a row's images add to its signature (they redraw when one lands).
pub fn pictures_landed() -> u64 {
    PICTURES_LANDED.with(std::cell::Cell::get)
}

/// A Host-relative media path (`/media/<asset>`); iOS also plays https
/// links, but the app only fetches from its Host, with its token.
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
            meta.push(tr!("Update Clarp to answer this kind of question"));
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
struct Report {
    shown: bool,
    x: f32,
    top: f32,
    width: f32,
    height: f32,
    view_top: f32,
    view_bottom: f32,
    /// The report numbers of its last three reports, newest first.
    seqs: [u64; 3],
}

impl Report {
    fn shown_in(top: f32, height: f32, view_top: f32, view_bottom: f32) -> bool {
        top + height > view_top + 4.0 && top < view_bottom - 4.0
    }
}

thread_local! {
    static SHOWN: std::cell::RefCell<(u64, std::collections::HashMap<String, Report>)> = std::cell::RefCell::default();
}

/// A drawn card reports where it is every 150 ms. A row the list dropped
/// stops: it has lapsed once another card has reported three times since
/// (counted in reports, not time, so a busy moment lapses nothing).
fn card_shown(id: &str, x: f32, top: f32, width: f32, height: f32, view_top: f32, view_bottom: f32) {
    let shown = Report::shown_in(top, height, view_top, view_bottom);
    SHOWN.with(|s| {
        let (seq, reports) = &mut *s.borrow_mut();
        *seq += 1;
        let report = reports.entry(id.to_owned()).or_insert(Report { shown, x, top, width, height, view_top, view_bottom, seqs: [0; 3] });
        *report = Report { shown, x, top, width, height, view_top, view_bottom, seqs: [*seq, report.seqs[0], report.seqs[1]] };
    });
}

/// The heights the cards on screen last reported (for the checks).
pub fn card_heights(app: &App) -> Vec<(String, f32)> {
    let ids = on_screen(app);
    SHOWN.with(|s| ids.into_iter().filter_map(|id| s.borrow().1.get(&id).map(|r| r.height).map(|h| (id, h))).collect())
}

/// Where a card on screen last was: its left, top, width and height (for
/// the checks, which click its hints).
pub fn card_rect(app: &App, id: &str) -> Option<(f32, f32, f32, f32)> {
    on_screen(app).contains(&id.to_owned()).then(|| SHOWN.with(|s| s.borrow().1.get(id).map(|r| (r.x, r.top, r.width, r.height)))).flatten()
}

/// The open chat's cards now on screen, top to bottom.
pub fn on_screen(app: &App) -> Vec<String> {
    SHOWN.with(|s| {
        let s = s.borrow();
        let reports = &s.1;
        let lapsed = |report: &Report| reports.values().any(|other| other.seqs[2] > report.seqs[0]);
        selectables(app).into_iter().filter(|id| reports.get(id).is_some_and(|r| r.shown && !lapsed(r))).collect()
    })
}

/// What J/K reach in the open chat, top to bottom: each message's image
/// blocks (a single image or a gallery) and then the cards made while it
/// was written.
pub fn selectables(app: &App) -> Vec<String> {
    let Some(rows) = app.active_messages() else { return Vec::new() };
    let mut ids = Vec::new();
    for row in rows.iter() {
        // A resolved decision's receipt.
        if !row.receipt.key.is_empty() {
            ids.push(row.receipt.key.to_string());
        }
        ids.extend(row.blocks.iter().filter(|b| !b.key.is_empty()).map(|b| b.key.to_string()));
        ids.extend(row.artifacts.iter().map(|a| a.id.to_string()));
        // A live item row that opens (a tool, a group, the fold).
        if row.live.expandable && !row.live.key.is_empty() {
            ids.push(row.live.key.to_string());
        }
        // Another agent's prompt, folded or open.
        if !row.prompt.key.is_empty() {
            ids.push(row.prompt.key.to_string());
        }
    }
    ids
}

/// An image block's key: its message and its place among the blocks.
pub fn image_key(row: &str, index: usize) -> String {
    format!("img:{row}:{index}")
}

/// The pictures of the image block `key` in the open chat.
fn image_block(app: &App, key: &str) -> Option<Vec<crate::MessageImage>> {
    let (row, index) = key.strip_prefix("img:")?.rsplit_once(':')?;
    let index: usize = index.parse().ok()?;
    let rows = app.active_messages()?;
    let found = rows.iter().find(|r| r.id == row)?;
    let block = found.blocks.row_data(index)?;
    Some(block.images.iter().collect())
}

thread_local! {
    /// The keyboard's tile in a gallery.
    static TILE: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    /// A viewer opened from the chat's keyboard: closing it goes back there.
    static RETURN_TO_CHAT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn tile() -> i32 {
    TILE.with(std::cell::Cell::get)
}

/// Whether the dialog closing was opened from a card (and so the chat, on
/// that card, gets the keyboard back); asking clears it.
pub fn take_return() -> bool {
    RETURN_TO_CHAT.with(|r| r.replace(false))
}

/// The key of the quiet line where agent messages were (`hidden_coordination`).
pub const COORDINATION_PREFIX: &str = "live:coordination:";

/// A live item row or another agent's prompt: O (or a click) opens and
/// folds it.
fn toggles(id: &str) -> bool {
    id.starts_with("live:") || id.starts_with("think-group:") || id.starts_with(clarp_core::agent_prompt::PREFIX)
}

/// O on a live item row or a prompt (or a click): opens or folds it, kept
/// by its key.
pub fn toggle_live(app: &App, key: &str) {
    // A stalled turn's Stop inside its Running box (#702): the chat's
    // own stop, as its key and stalled line stop it.
    if let Some(boxed) = key.strip_prefix(clarp_core::chat_view::STOP_PREFIX) {
        if let Some(session) = app.session_showing(boxed) {
            app.stop_session(&session);
            app.refresh(&[Change::Live(session)]);
        }
        return;
    }
    // Show work on a reply (Conversation view, #702) is the reply's, not a
    // card the keyboard is on.
    if !key.starts_with(clarp_core::chat_view::WORK_PREFIX) {
        *app.artifact_cursor.borrow_mut() = key.to_owned();
    }
    // The quiet line where agent messages were (#653): opening it reads the
    // chat again with them shown, in place, for this visit.
    if key.starts_with(COORDINATION_PREFIX) {
        let session = app.active_session();
        app.engine.borrow_mut().show_coordination(&session);
        app.refresh(&[Change::Conversation(session)]);
        return;
    }
    {
        let mut expanded = app.expanded.borrow_mut();
        if !expanded.remove(key) {
            expanded.insert(key.to_owned());
        }
    }
    let session = app.active_session();
    app.refresh(&[Change::Live(session), Change::Updates]);
}

/// W in the chat (Conversation view, #702): opens or folds the work of the
/// message the keyboard is on (the vim cursor's row, else the card or row
/// J/K is on), else of the latest turn: a finished turn's Show work, or
/// the running turn's Running box. False when the chat has neither.
pub fn show_work(app: &App) -> bool {
    let Some(messages) = app.active_messages() else { return false };
    let rows: Vec<crate::MessageRow> = messages.iter().collect();
    let session = app.active_session();
    let conversation = app.engine.borrow().chat_view_conversation(&session);
    let works: Vec<String> = rows
        .iter()
        .map(|r| {
            if !r.work_key.is_empty() {
                r.work_key.to_string()
            } else if conversation && r.live.kind == "fold" && r.live.expandable && matches!(r.live.status.as_str(), "running" | "stalled") {
                r.live.key.to_string()
            } else {
                String::new()
            }
        })
        .collect();
    let vim = crate::vim_view::cursor();
    let card = selected(app).unwrap_or_default();
    let at = [vim, card].into_iter().filter(|c| !c.is_empty()).find_map(|c| {
        let c = c.as_str();
        rows.iter().position(|r| r.id == c || r.live.key == c || r.receipt.key == c || r.prompt.key == c || r.artifacts.iter().any(|a| a.id == c))
    });
    let keys: Vec<&str> = works.iter().map(String::as_str).collect();
    let Some(index) = work_target(&keys, at) else { return false };
    toggle_live(app, &works[index]);
    true
}

/// Which row's work W opens: the row at the keyboard's place `at` when it
/// has work, else the next one after it (a turn's reply ends the turn),
/// else the latest; with no place, the latest. `works[i]` is row i's work
/// key ("" for none).
pub(crate) fn work_target(works: &[&str], at: Option<usize>) -> Option<usize> {
    let has = |i: &usize| !works[*i].is_empty();
    let latest = (0..works.len()).rev().find(has);
    match at.filter(|a| *a < works.len()) {
        Some(at) => (at..works.len()).find(has).or(latest),
        None => latest,
    }
}

/// The receipt `key` in the open chat.
fn receipt(app: &App, key: &str) -> Option<crate::ReceiptRow> {
    app.active_messages()?.iter().find(|r| r.receipt.key == key).map(|r| r.receipt)
}

/// A receipt whose decision card is in the chat (a link hint reaches it).
pub fn receipt_linked(app: &App, key: &str) -> bool {
    key.starts_with("receipt:") && receipt(app, key).is_some_and(|r| r.linked)
}

/// O on a receipt (or a click): the keyboard goes to the decision card it
/// answers, brought into view.
pub fn show_decision(app: &App, key: &str) {
    let Some(receipt) = receipt(app, key) else {
        eprintln!("clarp-slint: no receipt {key}");
        return;
    };
    let card = receipt.artifact_id.to_string();
    if !receipt.linked || !selectables(app).contains(&card) {
        eprintln!("clarp-slint: the decision card {card} is not in the chat");
        return;
    }
    let direction = if selectables(app).iter().position(|i| *i == card) < selectables(app).iter().position(|i| i == key) { -1 } else { 1 };
    TILE.with(|t| t.set(0));
    *app.artifact_cursor.borrow_mut() = card.clone();
    bring_into_view(app, &card, direction);
    app.refresh(&[Change::Updates]);
}

fn live_row(app: &App, key: &str) -> Option<crate::MessageRow> {
    app.active_messages()?.iter().find(|r| r.live.key == key)
}

/// O on what the keyboard is on (or its link hint's number): a card's
/// action, or an image enlarged.
pub fn activate(app: &App, window: &AppWindow, id: &str) {
    if id.starts_with("receipt:") {
        show_decision(app, id);
        return;
    }
    if toggles(id) {
        toggle_live(app, id);
        return;
    }
    if id.starts_with("img:") {
        open_image(app, window, id, tile());
    } else {
        open(app, window, id);
    }
}

/// Enlarges the image block `key` at picture `index`.
pub fn open_image(app: &App, window: &AppWindow, key: &str, index: i32) {
    let Some(images) = image_block(app, key) else {
        eprintln!("clarp-slint: no image block {key}");
        return;
    };
    let index = index.clamp(0, images.len().saturating_sub(1) as i32);
    *app.artifact_cursor.borrow_mut() = key.to_owned();
    TILE.with(|t| t.set(index));
    window.set_image_view_count(images.len() as i32);
    window.set_image_view_index(index);
    let session = app.active_session();
    let host = app.engine.borrow().transcript_image_host(&session).map(str::to_owned);
    if let Some(host) = host.as_deref() {
        for image in &images {
            upgrade_picture_for_lightbox(app, &session, host, &image.url);
        }
    }
    crate::model_sync::sync_model_rc(&window.get_image_view_images(), images, |m| window.set_image_view_images(m));
    crate::commands::open_overlay(app, window, "image");
    RETURN_TO_CHAT.with(|r| r.set(true));
    window.invoke_focus_image_view();
    app.refresh(&[Change::Updates]);
}

/// Left/Right in the enlarged image: the gallery's next or previous picture
/// (the gallery's tile follows).
pub fn image_view_moved(app: &App, window: &AppWindow, delta: i32) {
    let index = (window.get_image_view_index() + delta).clamp(0, (window.get_image_view_count() - 1).max(0));
    window.set_image_view_index(index);
    TILE.with(|t| t.set(index));
    window.global::<ArtifactBridge>().set_tile(index);
    let _ = app;
}

/// Left/Right on the keyboard's card: a gallery's tiles, an audio clip's
/// position (10 s); false when the card has neither.
pub fn nudge(app: &App, window: &AppWindow, direction: i32) -> bool {
    let Some(id) = selected(app) else { return false };
    if id.starts_with("img:") {
        let count = image_block(app, &id).map_or(0, |i| i.len() as i32);
        if count < 2 {
            return false;
        }
        let next = (tile() + direction).clamp(0, count - 1);
        TILE.with(|t| t.set(next));
        window.global::<ArtifactBridge>().set_tile(next);
        return true;
    }
    let Some(card) = card_item(app, &id).filter(|c| c.kind == "audio" && !c.action.is_empty()) else { return false };
    let length = (card.media_seconds > 0).then(|| Duration::from_secs(card.media_seconds as u64));
    crate::platform::audio::with(|audio| audio.seek_media(&id, 10 * i64::from(direction), length));
    true
}

/// S on an audio card: stops its clip.
pub fn stop(app: &App) -> bool {
    let Some(id) = selected(app).filter(|id| card_item(app, id).is_some_and(|c| c.kind == "audio")) else { return false };
    crate::platform::audio::with(|audio| audio.stop_media(&id));
    true
}

/// A click on a card's hint: what its key does, on that card.
fn hint_clicked(app: &App, window: &AppWindow, id: &str, action: &str) {
    *app.artifact_cursor.borrow_mut() = id.to_owned();
    match action {
        "open" => open(app, window, id),
        "browser" => {
            open_in_browser(app, id);
        }
        "send" => send(app, id),
        "discard" => discard(app, id),
        "keep-draft" => app.focus_transcript(),
        "seek" => {
            nudge(app, window, 1);
        }
        "stop" => {
            stop(app);
        }
        _ => match action.strip_prefix("answer:").and_then(|i| i.parse::<i32>().ok()) {
            Some(index) => {
                choose(app, id, index);
                send(app, id);
            }
            None => eprintln!("clarp-slint: no hint action {action}"),
        },
    }
    app.refresh(&[Change::Updates]);
    crate::commands::show_hints(app, window);
}

/// The keys of what the keyboard is on, for the shortcut bar.
pub fn selected_hints(app: &App) -> Option<Vec<(String, String)>> {
    let id = selected(app)?;
    // The keys as the user bound them.
    let overrides = crate::commands::overrides(app);
    let key = |action: &str| card_key(action, &overrides);
    if id.starts_with("live:") {
        let open = live_row(app, &id).is_some_and(|r| r.live.expanded);
        // i18n: chat, key hint on a selected item (imperative verb): fold or unfold it
        return Some(vec![(key("artifact-open"), if open { tr!("Collapse") } else { tr!("Expand") })]);
    }
    if id.starts_with("receipt:") {
        // i18n: chat, key hint on a decision receipt: scroll to its decision card (imperative)
        return Some(if receipt(app, &id).is_some_and(|r| r.linked) { vec![(key("artifact-open"), tr!("Show decision"))] } else { Vec::new() });
    }
    if id.starts_with(clarp_core::agent_prompt::PREFIX) {
        let open = app.active_messages()?.iter().any(|r| r.prompt.key == id && r.prompt.expanded);
        // i18n: chat, key hint on a selected item (imperative verb): fold or unfold it
        return Some(vec![(key("artifact-open"), if open { tr!("Collapse") } else { tr!("Expand") })]);
    }
    if id.starts_with("img:") {
        let gallery = image_block(app, &id).is_some_and(|i| i.len() > 1);
        // i18n: chat, key hint on a selected picture: show it large (imperative verb)
        let mut hints = vec![(key("artifact-open"), tr!("Enlarge"))];
        if gallery {
            // i18n: chat, key hint on a picture gallery: arrow keys move between tiles (here a verb-like hint: step through the tiles)
            hints.push((format!("{}/{}", key("artifact-back"), key("artifact-forward")).replace("Left/Right", "←/→"), tr!("verb" => "Tile")));
        }
        return Some(hints);
    }
    let card = card_item(app, &id)?;
    // A button with no key is no key hint.
    Some(card.hints.iter().filter(|h| !h.key.is_empty()).map(|h| (h.key.to_string(), h.label.to_string())).collect())
}

pub fn has_cards(app: &App) -> bool {
    !selectables(app).is_empty()
}

/// The card the keyboard is on, while it is on screen in the open chat.
pub fn selected(app: &App) -> Option<String> {
    let cursor = app.artifact_cursor.borrow().clone();
    (!cursor.is_empty() && on_screen(app).contains(&cursor)).then_some(cursor)
}

/// J/K: the next or previous card in the chat, scrolled into view when it
/// is not (all) on screen. Only a card on screen is stepped from (a cursor
/// left on a card the reader scrolled away from is not), and there is no
/// step past the first or last card. From none, J is the topmost card on
/// screen and K the lowest; with none on screen nothing happens, so K at
/// the latest message never sends the reader to a card far up. Only these
/// keypresses move the reader to a card.
pub fn step(app: &App, direction: i32) {
    let ids = selectables(app);
    let cursor = app.artifact_cursor.borrow().clone();
    let at = selected(app).and_then(|selected| ids.iter().position(|i| *i == selected));
    let shown = on_screen(app);
    let next = match at {
        Some(index) => match index.checked_add_signed(direction as isize).filter(|next| *next < ids.len()) {
            Some(next) => next,
            None => return,
        },
        None => {
            let Some(pick) = (if direction > 0 { shown.first() } else { shown.last() }) else { return };
            let Some(index) = ids.iter().position(|i| i == pick) else { return };
            index
        }
    };
    if ids[next] != cursor {
        TILE.with(|t| t.set(0));
    }
    *app.artifact_cursor.borrow_mut() = ids[next].clone();
    bring_into_view(app, &ids[next], direction);
    app.refresh(&[Change::Updates]);
}

/// Bringing the keyboard's card into view: which, which way it lies, the
/// report number of the last scroll (only reports after it count), and
/// how often it has been placed. The list estimates the rows it has not
/// drawn and corrects them as they draw, so a scroll can land elsewhere
/// than asked: the card is placed until its own report says it is in view.
struct Seek {
    id: String,
    direction: i32,
    since_seq: u64,
    scrolled: std::time::Instant,
    started: std::time::Instant,
    placements: u32,
    /// The card's last report (number and top): the list settles for a
    /// while after a scroll, so a place counts once it holds still.
    seen: Option<(u64, f32)>,
    /// How often its row was asked into view by the measured heights.
    rows_asked: u32,
}

thread_local! {
    /// When the last seek ended: its card's own report may still be on
    /// its way, so the selection is kept a moment longer.
    static SEEK_ENDED: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
    static SEEK: std::cell::RefCell<Option<Seek>> = const { std::cell::RefCell::new(None) };
    static SEEK_TIMER: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
    /// The report number and time of the last scroll a seek made: reports
    /// from before it say where cards were, not where they are.
    static LAST_SCROLL: std::cell::Cell<(u64, Option<std::time::Instant>)> = const { std::cell::Cell::new((0, None)) };
}

/// Whether J/K are still bringing a card into view (or just did).
pub fn seeking() -> bool {
    SEEK.with(|s| s.borrow().is_some()) || SEEK_ENDED.with(|e| e.get().is_some_and(|at| at.elapsed() < Duration::from_millis(500)))
}

/// Scrolls the chat so `id` is wholly in view: at once when it is drawn,
/// else a page at a time towards it (`direction`) until it is.
fn bring_into_view(app: &App, id: &str, direction: i32) {
    wake_tracking();
    let now = std::time::Instant::now();
    let (since_seq, scrolled) = LAST_SCROLL.with(std::cell::Cell::get);
    let scrolled = scrolled.unwrap_or(now - Duration::from_secs(1));
    SEEK.with(|s| *s.borrow_mut() = Some(Seek { id: id.to_owned(), direction, since_seq, scrolled, started: now, placements: 0, seen: None, rows_asked: 0 }));
    // A card on screen or near it is placed now; one further away is found
    // over the next frames.
    if seek_tick(app) {
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(30), || {
            let Some(app) = crate::app() else { return };
            if !seek_tick(&app) {
                SEEK_TIMER.with(|t| t.borrow_mut().take());
                if let Some(window) = crate::window() {
                    crate::commands::show_hints(&app, &window);
                }
                app.refresh(&[Change::Updates]);
            }
        });
        SEEK_TIMER.with(|t| *t.borrow_mut() = Some(timer));
    } else {
        SEEK_TIMER.with(|t| t.borrow_mut().take());
    }
}

/// Scrolls by `delta` for the seek, from report number `seq` on.
fn seek_scrolled(app: &App, delta: f32, direction: i32, placed: bool) {
    app.scroll_by(delta);
    let seq = SHOWN.with(|s| s.borrow().0);
    LAST_SCROLL.with(|l| l.set((seq, Some(std::time::Instant::now()))));
    SEEK.with(|s| {
        if let Some(seek) = s.borrow_mut().as_mut() {
            seek.since_seq = seq;
            seek.scrolled = std::time::Instant::now();
            seek.direction = direction;
            seek.placements += u32::from(placed);
            seek.seen = None;
        }
    });
}

/// The row of the open chat that holds `id` (as `selectables` finds it).
fn row_of(app: &App, id: &str) -> Option<usize> {
    let rows = app.active_messages()?;
    rows.iter().position(|row| {
        row.receipt.key == id
            || row.blocks.iter().any(|b| b.key == id)
            || row.artifacts.iter().any(|a| a.id == id)
            || (row.live.expandable && row.live.key == id)
            || row.prompt.key == id
    })
}

/// Asks the transcript to bring `row` into view by the rows' measured
/// heights; from report number `seq` on, the card's reports count.
fn seek_row_asked(app: &App, row: usize, direction: i32) {
    app.seek_row(row, direction > 0);
    let seq = SHOWN.with(|s| s.borrow().0);
    LAST_SCROLL.with(|l| l.set((seq, Some(std::time::Instant::now()))));
    SEEK.with(|s| {
        if let Some(seek) = s.borrow_mut().as_mut() {
            seek.since_seq = seq;
            seek.scrolled = std::time::Instant::now();
            seek.seen = None;
            seek.rows_asked += 1;
        }
    });
}

/// One step of bringing the card into view; false once it is there (or
/// out of reach).
fn seek_tick(app: &App) -> bool {
    const MARGIN: f32 = 12.0;
    let Some((id, mut direction, since_seq, scrolled, started, placements, seen, rows_asked)) =
        SEEK.with(|s| s.borrow().as_ref().map(|k| (k.id.clone(), k.direction, k.since_seq, k.scrolled, k.started, k.placements, k.seen, k.rows_asked)))
    else {
        return false;
    };
    let stop = || {
        SEEK.with(|s| s.borrow_mut().take());
        SEEK_ENDED.with(|e| e.set(Some(std::time::Instant::now())));
        false
    };
    if *app.artifact_cursor.borrow() != id || started.elapsed() > Duration::from_secs(10) {
        return stop();
    }
    // Gone from the chat (its row folded away or replaced): there is no
    // place to bring it to, and paging after it would carry the reader off.
    if !selectables(app).contains(&id) {
        return stop();
    }
    let waited = scrolled.elapsed();
    if since_seq > 0 && waited < Duration::from_millis(160) {
        return true;
    }
    // Its latest report since the last scroll, if any (a dropped row's is
    // stale: it has lapsed).
    let placed = SHOWN.with(|s| {
        let s = s.borrow();
        let lapsed = |report: &Report| s.1.values().any(|other| other.seqs[2] > report.seqs[0]);
        s.1.get(&id).filter(|r| r.seqs[0] > since_seq && !lapsed(r)).map(|r| (r.seqs[0], r.top, r.height, r.view_top, r.view_bottom))
    });
    if let Some((seq, top, height, view_top, view_bottom)) = placed {
        let delta = if top < view_top + MARGIN || height > view_bottom - view_top - 2.0 * MARGIN {
            top - view_top - MARGIN
        } else if top + height > view_bottom - MARGIN {
            top + height - view_bottom + MARGIN
        } else {
            0.0
        };
        // In view (or as near as the chat's ends let it be).
        // In view (or as near as the chat's ends let it be), and holding
        // still there since its last report.
        let still = seen.is_some_and(|(last, at)| last != seq && (at - top).abs() < 1.0);
        if (delta.abs() < 1.0 && still) || placements >= 6 {
            return stop();
        }
        if delta.abs() < 1.0 {
            SEEK.with(|s| {
                if let Some(seek) = s.borrow_mut().as_mut() {
                    seek.seen = Some((seq, top));
                }
            });
            return true;
        }
        seek_scrolled(app, delta, direction, true);
        // Where it now should be, until it reports.
        SHOWN.with(|s| {
            if let Some(report) = s.borrow_mut().1.get_mut(&id) {
                report.top -= delta;
                report.shown = Report::shown_in(report.top, report.height, report.view_top, report.view_bottom);
            }
        });
        return true;
    }
    // Not drawn yet: its row is brought into view by the rows' measured
    // heights (the list's own positions of rows it has not drawn are
    // estimates that shift as it draws them, so paging by them can pass
    // the card back and forth), and then its own report places it. The
    // transcript takes a few frames; the card reports every 150 ms.
    if rows_asked < 3 && (rows_asked == 0 || waited >= Duration::from_millis(700)) {
        if let Some(row) = row_of(app, &id) {
            seek_row_asked(app, row, direction);
            return true;
        }
    }
    if rows_asked > 0 && rows_asked < 3 {
        return true;
    }
    // Else a page towards it, then wait for the rows there to report
    // (each card every 150 ms, once drawn), and page on towards it by the
    // cards that did: past them, or back if it was passed.
    if since_seq > 0 {
        let ids = selectables(app);
        let target = ids.iter().position(|i| *i == id).unwrap_or(0);
        let fresh: Vec<usize> = SHOWN.with(|s| {
            let s = s.borrow();
            ids.iter().enumerate().filter(|(_, i)| s.1.get(*i).is_some_and(|r| r.shown && r.seqs[0] > since_seq)).map(|(index, _)| index).collect()
        });
        match (fresh.first(), fresh.last()) {
            (Some(first), _) if target < *first => direction = -1,
            (_, Some(last)) if target > *last => direction = 1,
            // Among the cards drawn: its own report is on its way.
            (Some(_), Some(_)) if waited < Duration::from_millis(900) => return true,
            (None, None) if waited < Duration::from_millis(400) => return true,
            _ => {}
        }
    }
    let page = SHOWN.with(|s| s.borrow().1.values().map(|r| r.view_bottom - r.view_top).find(|band| *band > 0.0)).unwrap_or(400.0) * 0.8;
    seek_scrolled(app, page * direction as f32, direction, false);
    true
}

/// Escape on a card: the keyboard leaves it (stays on the chat).
pub fn leave(app: &App) {
    app.artifact_cursor.borrow_mut().clear();
    SEEK.with(|s| s.borrow_mut().take());
    app.refresh(&[Change::Updates]);
}

/// A card's action (Enter on the selected card, or a click).
pub fn open(app: &App, window: &AppWindow, id: &str) {
    // A failed turn's card: its buttons and Details.
    if crate::turn_error_view::open(app, window, id) {
        return;
    }
    if id.starts_with("receipt:") {
        show_decision(app, id);
        return;
    }
    if toggles(id) {
        toggle_live(app, id);
        return;
    }
    let Some(artifact) = artifact(app, id) else { return };
    *app.artifact_cursor.borrow_mut() = id.to_owned();
    // A summary list left the form's body out: it opens once it is read.
    if text(&artifact, "type") == "html_form" && !clarp_core::artifact_summary::complete(&artifact) {
        await_whole(app, id, Then::Open);
        app.refresh(&[Change::Updates]);
        return;
    }
    let network = network_grant(&artifact);
    match text(&artifact, "type").as_str() {
        // When in-panel HTML preview is enabled (Standard mode by default, or
        // explicitly On), open HTML forms and rich reports inside the right-hand
        // side panel with a lazy child WebView; otherwise open in the system browser.
        "html_form" if opens_in_browser(&artifact) && clarp_core::prefs::in_panel_webview_enabled(app.engine.borrow().settings()) => {
            crate::updates_view::open_report(app, window, id);
            RETURN_TO_CHAT.with(|r| r.set(true));
        }
        // A form, and a report with pictures or layout, open in the
        // browser: a report on a bridge-free page that may reach the web
        // over HTTPS (form_server::REPORT_POLICY), a form under its exact
        // grants. A plain report is Clarp's quick preview (B: the browser).
        "html_form" if opens_in_browser(&artifact) => {
            let interactive = !is_report(&artifact);
            let version = artifact.get("version").cloned().unwrap_or(Value::Null);
            let events = {
                let mut engine = app.engine.borrow_mut();
                if !interactive || !engine.form_events_supported() {
                    None
                } else {
                    match engine.open_form_events(id, &version) {
                        Ok(key) => Some(crate::form_server::Events { store: engine.form_event_store(), key, origin: engine.form_event_origin() }),
                        Err(error) => {
                            eprintln!("clarp-slint: the form's event log is unavailable: {error}");
                            // i18n: form card status: the form's event recording failed; {} is the error
                            engine.set_artifact_status(id, &tr!("Event log: {}", error));
                            None
                        }
                    }
                }
            };
            let owner_origin = app.engine.borrow().form_event_origin();
            match crate::form_server::serve(id, version, &text(&artifact, "content"), events, &network, interactive, &owner_origin) {
                Ok(url) => {
                    let kind = if interactive { "form" } else { "report" };
                    eprintln!("clarp-slint: opening the {kind} {id} in the browser (pid {}); window {}", std::process::id(), window_state(window));
                    crate::view::open_page(&url);
                    watch_window(id);
                }
                Err(error) => {
                    eprintln!("clarp-slint: {error}");
                    // i18n: artifact card status: the form or report did not open; {} is the reason
                    app.engine.borrow_mut().set_artifact_problem(id, &tr!("Not opened: {}", error));
                }
            }
        }
        // A decision is answered with its digits: opening it puts the
        // chat's keyboard on it.
        "decision" | "question" => app.focus_transcript(),
        "video" => download(app, &artifact, "video"),
        "file" if crate::artifact_panel::is_pdf_artifact(&artifact)
            && clarp_core::prefs::in_panel_webview_enabled(app.engine.borrow().settings()) =>
        {
            crate::artifact_panel::open_pdf(app, window, id);
            RETURN_TO_CHAT.with(|r| r.set(true));
        }
        "file" => download(app, &artifact, "file"),
        "directory" => open_directory(app, &artifact),
        "workflow_run" => crate::open_link(&text(&artifact, "run_url")),
        "audio" => {
            let url = text(&artifact, "url");
            match host_path(&url) {
                Some(path) => {
                    let path = path.to_owned();
                    crate::platform::audio::with(|audio| audio.toggle_media(id, &path));
                }
                None => eprintln!("clarp-slint: not playing {url}: only the Host's media plays"),
            }
        }
        "plan" if detail(app, id).is_some() || clarp_core::artifact_summary::plan_marker(&artifact).is_some() => {
            crate::updates_view::open_report(app, window, id);
            RETURN_TO_CHAT.with(|r| r.set(true));
        }
        "code_change" | "data" | "release" if detail(app, id).is_some() => {
            crate::updates_view::open_report(app, window, id);
            RETURN_TO_CHAT.with(|r| r.set(true));
        }
        // Not report_for_artifact: it sanitizes the whole body to answer.
        _ if artifact.as_object().is_some_and(clarp_core::text::artifact_is_viewable_report) => {
            crate::updates_view::open_report(app, window, id);
            RETURN_TO_CHAT.with(|r| r.set(true));
        }
        // Nothing to open: Enter only selects.
        _ => {}
    }
    app.refresh(&[Change::Updates]);
}

/// Whether the window is shown, for the log around a browser open.
fn window_state(window: &AppWindow) -> String {
    let w = window.window();
    format!("visible={} minimized={} maximized={} fullscreen={}", w.is_visible(), w.is_minimized(), w.is_maximized(), w.is_fullscreen())
}

/// The window two seconds after a page opened, to tell a hidden or
/// minimized window from one the compositor took out of view.
fn watch_window(id: &str) {
    let id = id.to_owned();
    slint::Timer::single_shot(Duration::from_secs(2), move || {
        if let Some(window) = crate::window() {
            eprintln!("clarp-slint: 2 s after opening {id}: window {}", window_state(&window));
        }
    });
}

/// Whether HTML would lose much as Markdown: pictures, styling, scripts,
/// tables, media or frames. Case-insensitive, without copying the page.
pub fn rich_html(html: &str) -> bool {
    const TAGS: &[&str] = &["img", "style", "script", "svg", "canvas", "video", "audio", "iframe", "table", "link", "picture"];
    let bytes = html.as_bytes();
    html.match_indices('<').any(|(at, _)| {
        let rest = &bytes[at + 1..];
        TAGS.iter().any(|tag| {
            rest.len() > tag.len()
                && rest[..tag.len()].eq_ignore_ascii_case(tag.as_bytes())
                && !rest[tag.len()].is_ascii_alphanumeric()
        })
    })
}

thread_local! {
    /// rich_html per report and version, as cards are built on every refresh.
    static RICH: std::cell::RefCell<std::collections::HashMap<String, bool>> = std::cell::RefCell::default();
}

/// The origins a form or report may reach (Host contract 59): top-level,
/// as both list representations have it (flat-v1 has no `payload`).
fn network_grant(artifact: &Value) -> Value {
    artifact.get("connect_origins").cloned().unwrap_or(Value::Null)
}

/// What O on an html_form does: a form, or a report with pictures or
/// layout, opens in the browser; a plain report in Clarp's preview.
fn opens_in_browser(artifact: &Value) -> bool {
    if !is_report(artifact) {
        return true;
    }
    let key = format!("{}\u{0}{}\u{0}{}", text(artifact, "artifact_id"), artifact.get("version").unwrap_or(&Value::Null), text(artifact, "updated_at"));
    if let Some(rich) = RICH.with(|r| r.borrow().get(&key).copied()) {
        return rich;
    }
    // Not read yet (a summary row): decided when it opens, not cached.
    if artifact.get("content").is_none() {
        return false;
    }
    let rich = rich_html(artifact.get("content").and_then(Value::as_str).unwrap_or_default());
    RICH.with(|r| r.borrow_mut().insert(key, rich));
    rich
}

/// Serves an HTML form, HTML report, or standalone SVG artifact on the local
/// loopback `form_server` and returns its URL (never exposing Host auth tokens).
pub fn serve_html_url(app: &App, id: &str) -> Option<String> {
    let artifact = artifact(app, id)?;
    let kind = text(&artifact, "type");
    if kind == "html_form" && !clarp_core::artifact_summary::complete(&artifact) {
        return None;
    }
    let content = artifact.get("content").and_then(Value::as_str).unwrap_or_default();
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }
    let is_svg = trimmed.len() >= 4 && trimmed[..4].eq_ignore_ascii_case("<svg");
    let is_html = match kind.as_str() {
        "html_form" => true,
        "document" | "research" | "file" => is_svg || clarp_core::text::looks_like_html_report(trimmed),
        _ => is_svg,
    };
    if !is_html {
        return None;
    }
    let interactive = kind == "html_form" && !is_report(&artifact);
    let version = artifact.get("version").cloned().unwrap_or(Value::Null);
    let network = if interactive { network_grant(&artifact) } else { Value::Null };
    let events = if !interactive {
        None
    } else {
        let mut engine = app.engine.borrow_mut();
        if !engine.form_events_supported() {
            None
        } else {
            match engine.open_form_events(id, &version) {
                Ok(key) => Some(crate::form_server::Events {
                    store: engine.form_event_store(),
                    key,
                    origin: engine.form_event_origin(),
                }),
                Err(error) => {
                    eprintln!("clarp-slint: the form's event log is unavailable: {error}");
                    // i18n: form card status: the form's event recording failed; {} is the error
                    engine.set_artifact_status(id, &tr!("Event log: {}", error));
                    None
                }
            }
        }
    };
    let owner_origin = app.engine.borrow().form_event_origin();
    let wrapped;
    let body = if is_svg && !interactive {
        wrapped = format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><style>html,body{{margin:0;padding:12px;display:flex;align-items:center;justify-content:center;min-height:100vh;box-sizing:border-box;background:#ffffff;}}svg{{max-width:100%;height:auto;}}</style></head><body>{trimmed}</body></html>"
        );
        wrapped.as_str()
    } else {
        content
    };
    match crate::form_server::serve(id, version, body, events, &network, interactive, &owner_origin) {
        Ok(url) => Some(url),
        Err(error) => {
            eprintln!("clarp-slint: {error}");
            // i18n: artifact card status: the form or report did not open; {} is the reason
            app.engine.borrow_mut().set_artifact_problem(id, &tr!("Not opened: {}", error));
            None
        }
    }
}

/// An HTML report's whole page in a new browser window, whatever O does
/// with it: a read-only html_form, or a document or research written in
/// HTML, on the bridge-free report page. A form opens with its events and grants.
pub fn open_in_browser(app: &App, id: &str) -> bool {
    let Some(artifact) = artifact(app, id) else { return false };
    let kind = text(&artifact, "type");
    if kind == "html_form" && !clarp_core::artifact_summary::complete(&artifact) {
        await_whole(app, id, Then::Browser);
        app.refresh(&[Change::Updates]);
        return true;
    }
    let Some(url) = serve_html_url(app, id) else {
        eprintln!("clarp-slint: {id} ({kind}) has no HTML page to open");
        return false;
    };
    eprintln!("clarp-slint: opening {id} in the browser (pid {})", std::process::id());
    crate::view::open_page(&url);
    watch_window(id);
    true
}

/// B, or Ctrl+K's "Open in browser": the report on screen in Clarp's
/// viewer, else the selected card, else the latest HTML report on screen.
pub fn open_in_browser_here(app: &App, window: &AppWindow) -> bool {
    if window.get_overlay() == "report" {
        return open_in_browser(app, &crate::updates_view::current_report());
    }
    if let Some(id) = selected(app) {
        return open_in_browser(app, &id);
    }
    let html = |id: &String| artifact_quiet(app, id).is_some_and(|a| {
        let content = a.get("content").and_then(Value::as_str).unwrap_or_default();
        match text(&a, "type").as_str() {
            "html_form" => is_report(&a),
            "document" | "research" => clarp_core::text::looks_like_html_report(content),
            _ => false,
        }
    });
    match on_screen(app).into_iter().rev().find(html) {
        Some(id) => open_in_browser(app, &id),
        None => false,
    }
}

/// What to do with a card once its body is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Then {
    Open,
    Browser,
}

thread_local! {
    /// The card waiting for its body (a summary row's form or report).
    static AWAITING: std::cell::RefCell<Option<(String, Then)>> = const { std::cell::RefCell::new(None) };
}

/// Asks for the card's left-out body; it opens when it is in.
fn await_whole(app: &App, id: &str, then: Then) {
    let state = app.engine.borrow_mut().need_artifact(id);
    if let Some((previous, _)) = AWAITING.with(|a| a.borrow_mut().replace((id.to_owned(), then))).filter(|(p, _)| p != id) {
        app.engine.borrow_mut().release_artifact(&previous);
        app.engine.borrow_mut().set_artifact_status(&previous, "");
    }
    if matches!(state, clarp_engine::Hydration::Loading | clarp_engine::Hydration::Omitted) {
        // i18n: artifacts gallery footer while it loads
        app.engine.borrow_mut().set_artifact_status(id, &tr!("Loading…"));
    }
}

/// After the engine's changes: the card waiting for its body opens once it
/// is in, or says why it cannot.
pub fn settle_hydration(app: &App) {
    use clarp_engine::Hydration;
    let Some((id, then)) = AWAITING.with(|a| a.borrow().clone()) else { return };
    let state = app.engine.borrow().artifact_hydration(&id);
    if matches!(state, Hydration::Loading | Hydration::Omitted) {
        return;
    }
    AWAITING.with(|a| a.borrow_mut().take());
    app.engine.borrow_mut().release_artifact(&id);
    match state {
        Hydration::Ready => {
            app.engine.borrow_mut().set_artifact_status(&id, "");
            // Opened after this refresh, as a key press would.
            slint::Timer::single_shot(Duration::ZERO, move || {
                let (Some(app), Some(window)) = (crate::app(), crate::window()) else { return };
                match then {
                    Then::Open => open(&app, &window, &id),
                    Then::Browser => {
                        open_in_browser(&app, &id);
                    }
                }
            });
        }
        // i18n: artifact card status: its full content did not load; {} is why
        Hydration::Failed(why) => app.engine.borrow_mut().set_artifact_problem(&id, &tr!("Not loaded: {}", why)),
        // Deleted: the engine took its card away and said so.
        Hydration::Gone | Hydration::Unknown | Hydration::Loading | Hydration::Omitted => {}
    }
}

fn artifact_quiet(app: &App, id: &str) -> Option<Value> {
    app.engine.borrow().update_artifacts().iter().find(|a| text(a, "artifact_id") == id).cloned()
}

/// An HTML form artifact's body for the report viewer, read as Markdown
/// straight from its HTML. The viewer keeps text and links only, so the
/// Host-resource sanitizing of report_for_artifact (capture regexes over
/// every data: picture and font) would be thrown away; on a 1.16 MB report
/// it held the window for seconds.
pub fn html_report(app: &App, id: &str) -> Option<clarp_core::json::Object> {
    let artifact = app.engine.borrow().artifact_by_id(id)?;
    let content = artifact.get("content").and_then(Value::as_str)?;
    if text(&artifact, "type") != "html_form" || content.trim().is_empty() || !clarp_core::text::looks_like_html_report(content) {
        return None;
    }
    let body = crate::updates_view::html_markdown(content);
    serde_json::json!({
        "artifact_id": id,
        "title": text(&artifact, "title"),
        "summary": text(&artifact, "summary"),
        "type": "html_form",
        "isHtml": true,
        "converted": true,
        "body": body,
        "rawSource": content,
    })
        .as_object()
        .cloned()
}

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

#[cfg(test)]
mod picture_tests {
    use super::{PICTURE_SIDE, picture_pixels};

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbImage::new(width, height)
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("encodes");
        bytes
    }

    #[test]
    fn a_large_picture_is_kept_at_most_picture_side_and_a_small_one_whole() {
        let big = picture_pixels(&png(3840, 2160)).expect("decodes");
        assert_eq!((big.width(), big.height()), (PICTURE_SIDE, 1152));
        let small = picture_pixels(&png(400, 240)).expect("decodes");
        assert_eq!((small.width(), small.height()), (400, 240));
        assert!(super::picture_is_small(&png(400, 240)) && !super::picture_is_small(&png(3840, 2160)));
        assert!(picture_pixels(b"not an image").is_err());
    }

    #[test]
    fn gallery_and_inline_caps_downsample_4k_to_display_pixels() {
        let bytes = png(3840, 2160);
        let (tile, downscaled) = super::picture_pixels_capped(&bytes, super::GALLERY_TILE_SIDE).expect("decodes");
        assert!(downscaled);
        assert_eq!((tile.width(), tile.height()), (super::GALLERY_TILE_SIDE, 225));
        let (inline, downscaled) = super::picture_pixels_capped(&bytes, super::INLINE_PICTURE_SIDE).expect("decodes");
        assert!(downscaled);
        assert_eq!((inline.width(), inline.height()), (super::INLINE_PICTURE_SIDE, 540));
        let (small, downscaled) = super::picture_pixels_capped(&png(320, 200), super::GALLERY_TILE_SIDE).expect("decodes");
        assert!(!downscaled);
        assert_eq!((small.width(), small.height()), (320, 200));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn w_opens_the_work_at_the_keyboard_else_the_next_turns_else_the_latest() {
        // Rows: a prompt, a reply with work, a card, a reply with work, the Running box.
        let works = ["", "live:work:t-1", "", "live:work:t-2", "live:fold:t-3"];
        assert_eq!(work_target(&works, None), Some(4), "no place: the latest turn, the running one");
        assert_eq!(work_target(&works, Some(1)), Some(1), "on a reply: its own work");
        assert_eq!(work_target(&works, Some(0)), Some(1), "on a prompt: its turn's reply");
        assert_eq!(work_target(&works, Some(2)), Some(3), "on a card in a turn: that turn's reply");
        let finished = ["", "live:work:t-1", "", ""];
        assert_eq!(work_target(&finished, Some(3)), Some(1), "after the last reply: the latest");
        assert_eq!(work_target(&finished, Some(9)), Some(1), "a place gone from the chat: the latest");
        assert_eq!(work_target(&["", ""], None), None, "nothing to open");
        assert_eq!(work_target(&[], Some(0)), None);
    }

    #[test]
    fn a_countdown_counts_down_then_up() {
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(countdown(100 + 86_400 + 3 * 3600 + 4 * 60 + 5, 100), pair("Remaining", "1d 03:04:05"));
        assert_eq!(countdown(100, 99), pair("Remaining", "00:00:01"));
        assert_eq!(countdown(100, 100), pair("Target reached", "Now"));
        assert_eq!(countdown(100, 159), pair("Target reached", "Now"));
        assert_eq!(countdown(100, 160), pair("Since target", "00:01:00"));
    }

    #[test]
    fn a_cancelled_decision_says_why() {
        let cancelled = |choice: &str| {
            let artifact = serde_json::json!({"artifact_id": "d", "type": "decision", "decision": {"status": "cancelled", "resolved_choice": choice}});
            artifact_item(&artifact).resolved.to_string()
        };
        assert_eq!(cancelled("withdrawn"), "Withdrawn by agent");
        assert_eq!(cancelled("superseded"), "Closed by your reply");
        assert_eq!(cancelled(""), "Discarded");
    }

    /// The Host's default representation: the flat fields again under
    /// `payload` (server/lib/artifacts.py `_public`).
    fn with_payload(flat: &Value) -> Value {
        const PUBLIC: &[&str] = &["content", "url", "version", "read_only", "connect_origins", "answer_schema", "columns", "rows",
            "duration_ms", "mime_type", "file_name", "commit", "branch", "repository", "diff", "files_changed", "target_at",
            "conclusion", "current_step", "total_steps", "completed_steps", "run_url", "workflow_name", "sources", "relative_path", "root"];
        let mut full = flat.clone();
        let payload: serde_json::Map<String, Value> =
            flat.as_object().unwrap().iter().filter(|(k, _)| PUBLIC.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
        full["payload"] = Value::Object(payload);
        full
    }

    /// A card's fields and its lists' rows (models compare by pointer).
    fn card(artifact: &Value) -> String {
        use slint::Model;
        let item = artifact_item(artifact);
        let rows = |model: Vec<String>| model.join("|");
        format!(
            "{item:?} first_row={} head={} hints={} options={}",
            rows(item.first_row.iter().map(|r| format!("{r:?}")).collect()),
            rows(item.head.iter().map(|r| format!("{r:?}")).collect()),
            rows(item.hints.iter().map(|r| format!("{r:?}")).collect()),
            rows(item.options.iter().map(|r| format!("{r:?}")).collect()),
        )
    }

    #[test]
    fn every_card_reads_the_same_from_flat_v1_as_from_the_full_representation() {
        use serde_json::json;
        let flat = [
            json!({"artifact_id": "r", "type": "html_form", "title": "Report", "status": "ready", "content": "<p>Hi</p>", "version": 2,
                   "read_only": true, "connect_origins": ["https://api.example"], "updated_at": 5}),
            json!({"artifact_id": "f", "type": "html_form", "title": "Form", "status": "ready", "content": "<form></form>", "version": 1,
                   "answer_schema": {"type": "object", "properties": {"a": {"type": "string"}}}}),
            json!({"artifact_id": "d", "type": "decision", "title": "Ship?", "status": "ready",
                   "decision": {"decision_id": "d1", "status": "pending", "revision": 1}}),
            json!({"artifact_id": "q", "type": "question", "title": "Which?", "status": "ready",
                   "decision": {"decision_id": "q1", "status": "pending", "revision": 1, "response_type": "text_input"}}),
            json!({"artifact_id": "p", "type": "plan", "title": "Plan", "status": "active", "plan": {"total_count": 3, "completed_count": 1}}),
            json!({"artifact_id": "doc", "type": "document", "title": "Notes", "summary": "S", "content": "# Notes"}),
            json!({"artifact_id": "data", "type": "data", "title": "Rows", "columns": ["a"], "rows": [[1]]}),
            json!({"artifact_id": "au", "type": "audio", "title": "Clip", "url": "/media/a.m4a", "duration_ms": 1000}),
            json!({"artifact_id": "cc", "type": "code_change", "title": "Diff", "commit": "abc", "branch": "b", "files_changed": 2}),
            json!({"artifact_id": "wf", "type": "workflow_run", "title": "CI", "conclusion": "failure", "total_steps": 4, "completed_steps": 2}),
            json!({"artifact_id": "cd", "type": "countdown", "title": "Launch", "target_at": 1_900_000_000_000_i64}),
        ];
        for flat in &flat {
            let full = with_payload(flat);
            assert_eq!(card(flat), card(&full), "{}", flat["artifact_id"]);
            assert_eq!(is_report(flat), is_report(&full), "{}", flat["artifact_id"]);
            assert_eq!(network_grant(flat), network_grant(&full), "{}", flat["artifact_id"]);
            let id = flat["artifact_id"].as_str().unwrap();
            assert_eq!(
                clarp_core::text::report_for_artifact(std::slice::from_ref(flat), id, "http://host"),
                clarp_core::text::report_for_artifact(std::slice::from_ref(&full), id, "http://host"),
                "{id}"
            );
        }
        assert!(is_report(&flat[0]) && !is_report(&flat[1]));
        assert_eq!(network_grant(&flat[0]), serde_json::json!(["https://api.example"]));
    }

    /// The Host's rule (server/lib/html_forms.py): an html_form is a report
    /// exactly when `read_only` is true; the flag is flattened, so every
    /// representation carries it. The canonical snapshot's forms (empty
    /// `answer_schema` in the payload, no `read_only`) are forms on the Host,
    /// and the desktop reads them so in every shape.
    #[test]
    fn html_forms_are_reports_exactly_when_the_host_says_read_only() {
        let fixture = |name: &str| -> Value {
            let path = format!("{}/../tests/fixtures/summary-v1/{name}", env!("CARGO_MANIFEST_DIR"));
            serde_json::from_slice(&std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))).unwrap()
        };
        let mut seen = 0;
        for list in ["01-artifacts-flat-v1.body", "01-artifacts-default.body", "01-artifacts-summary-v1.body"] {
            for row in fixture(list)["artifacts"].as_array().unwrap().iter().filter(|r| r["type"] == "html_form") {
                let host = row.get("read_only").or_else(|| row["payload"].get("read_only")) == Some(&Value::Bool(true));
                assert_eq!(is_report(row), host, "{list}: {}", row["title"]);
                assert_eq!(artifact_item(row).label, if host { "REPORT" } else { "FORM" }, "{list}: {}", row["title"]);
                seen += 1;
            }
        }
        for shape in ["default", "flat-v1", "bogus"] {
            assert!(!is_report(&fixture(&format!("04-item-html_form_report-{shape}.body"))["artifact"]), "{shape}");
        }
        assert_eq!(seen, 18, "six forms in each of three lists");
        // A read-only report keeps its flag at the top level in flat-v1.
        assert!(is_report(&serde_json::json!({"type": "html_form", "read_only": true})));
    }

    #[test]
    fn only_unfinished_states_get_a_badge() {
        assert_eq!(badge("cancelled"), "Cancelled");
        assert_eq!(badge("active"), "");
    }
}
