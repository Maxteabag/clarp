//! Engine state as Slint rows: chats, messages, tool cards, attachments,
//! and the reading theme's palette.

mod markdown;
mod rows;
mod theme;

#[cfg(test)]
mod tests;

use slint::SharedString;

use crate::{Attachment, ChatRow};

#[allow(unused_imports)]
pub(crate) use markdown::{
    Highlight, coalesce_plain_prose, language_name, message_block, styled, table_columns,
    with_highlight,
};
#[allow(unused_imports)]
pub(crate) use rows::{
    QueueGrace, RowCache, SEND_STATUS_GRACE, Shown, message_row, message_stamp, queued_shown,
    receipt_key, receipt_row, record_in_place_update, reuse_message_blocks,
    reuse_message_row_models, send_status_due, sync_rows, sync_stats, tool_row,
};
#[allow(unused_imports)]
pub(crate) use theme::{
    apply_app_theme, apply_theme, chrome_family, color, font_list, load_fonts, mono_family, resolved_font,
    theme_font,
};

thread_local! {
    /// Settings → Fold agent prompts: whether a prompt from another agent
    /// shows folded until it is opened (opening flips it either way).
    static PROMPTS_FOLDED: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

pub(crate) fn set_prompts_folded(folded: bool) {
    PROMPTS_FOLDED.with(|f| f.set(folded));
}

/// Whether the prompt `key` shows open: toggled from the default.
pub(crate) fn prompt_open(expanded: &std::collections::HashSet<String>, key: &str) -> bool {
    expanded.contains(key) == PROMPTS_FOLDED.with(std::cell::Cell::get)
}

/// Opens a local file with the desktop's app for it; checks record it to
/// `CLARP_TEST_OPEN_URL` instead.
pub(crate) fn open_file(path: &std::path::Path) -> Result<(), String> {
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(record) = std::env::var_os("CLARP_TEST_OPEN_URL").filter(|p| !p.is_empty()) {
        use std::io::Write;
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(record).map_err(|e| e.to_string())?;
        return writeln!(log, "file://{}", path.display()).map_err(|e| e.to_string());
    }
    crate::platform::opener::open(&path.to_string_lossy(), false);
    Ok(())
}

pub(crate) fn stamp(epoch_millis: i64) -> String {
    if epoch_millis <= 0 {
        return String::new();
    }
    clarp_core::time_format::chat_stamp(epoch_millis, &chrono::Local::now())
}

/// A working agent's row shows its turn's running time where the last
/// message's time stands (#354), said as a running time ("working 15s") so
/// it never reads as a message's stamp beside the others' clock times; idle,
/// or from a Host that does not say when the turn started, the last
/// message's time.
pub(crate) fn row_stamp(busy: bool, turn_started_at: Option<i64>, last_activity: i64) -> String {
    match turn_started_at {
        // i18n: chat list row stamp while the agent works; {} is how long ("6m 39s") (lowercase)
        Some(started) if busy => clarp_core::tr!("working {}", clarp_core::time_format::turn_elapsed(chrono::Utc::now().timestamp_millis() - started)),
        _ => stamp(last_activity),
    }
}

thread_local! {
    static TURN_CLOCK: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
}

/// Ticks the running turns' times once a second, rewriting only the rows
/// whose stamp changed, not the list.
pub(crate) fn start_turn_clock() {
    let timer = slint::Timer::default();
    // Why an agent cannot answer (#918) ticks every tenth second only.
    let ticks = std::cell::Cell::new(0u32);
    timer.start(slint::TimerMode::Repeated, std::time::Duration::from_secs(1), move || {
        if let Some(app) = crate::app() {
            app.tick_turn_stamps();
            app.tick_stall_notices();
            ticks.set((ticks.get() + 1) % 10);
            if ticks.get() == 0 {
                app.tick_availability();
            }
            crate::queue_strip::tick(&app);
            crate::triage::tick(&app);
        }
    });
    TURN_CLOCK.with(|t| *t.borrow_mut() = Some(timer));
}

pub(crate) fn initial(name: &str) -> SharedString {
    name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into()
}

/// Text for a one-line slot: runs of whitespace (newlines and tabs too)
/// become one space, since `overflow: elide` still draws every line.
pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `host_offset_ms`: the row's Host clock minus this machine's, for the
/// wait in its availability line.
pub(crate) fn session_row(
    engine: &clarp_engine::Engine,
    row: &clarp_core::roster::AgentRow,
    depth: usize,
    selected: &str,
    offset: i64,
) -> ChatRow {
    let mut chat = chat_row(row, depth, selected, offset);
    if engine.uses_tiers(&row.session, &row.backend) {
        let tiers = engine.session_tiers(&row.session);
        chat.tier = clarp_core::catalog::session_label(tiers, &row.model, &row.model_label).into();
        if let Some(line) = clarp_core::catalog::tier_status(&chat.activity, &row.backend, &row.model) {
            chat.activity = line.into();
        }
        if let Some(line) = clarp_core::catalog::tier_status(&row.status_text, &row.backend, &row.model)
            && row.preview().is_empty()
        {
            // i18n: Chats, empty preview for a conversation with no messages.
            chat.preview = if line.is_empty() { clarp_core::tr!("No messages yet") } else { one_line(&line) }.into();
        }
    }
    chat
}

pub(crate) fn chat_row(row: &clarp_core::roster::AgentRow, depth: usize, selected: &str, host_offset_ms: i64) -> ChatRow {
    // A chat with no message yet says so in words (or shows its live status);
    // its folder is no subtitle (a Host's internal path read as noise, #910 VQ-22).
    let last = row.preview();
    let preview = if !last.is_empty() {
        one_line(&last)
    } else if !row.status_text.trim().is_empty() {
        one_line(&row.status_text)
    } else {
        // i18n: chat list, subtitle of a chat that has no messages yet
        clarp_core::tr!("No messages yet")
    };
    let activity = row_activity(row, clarp_core::availability::Clock::now(host_offset_ms));
    let mut chat = ChatRow {
        session: row.session.clone().into(),
        initial: initial(&row.name),
        name: row.name.clone().into(),
        stamp: row_stamp(row.busy, row.turn_started_at, row.last_activity).into(),
        preview: preview.into(),
        activity: activity.into(),
        depth: depth as i32,
        queued: queued_shown(&row.session, row.queue_count),
        queue_paused: row.queue_paused,
        busy: row.busy,
        unread: row.unread,
        muted: row.muted,
        selected: row.session == selected,
        jobs: row.background_job_count,
        sub_agents: row.sub_agent_count,
        children: row.running_children,
        host: row.host.clone().into(),
        moved: row.moved.clone().into(),
        ..ChatRow::default()
    };
    (chat.running_helpers, chat.running_processes) = running_work(&chat, 0);
    chat
}

/// The row's status line: why the agent cannot answer now (#918), else a
/// stalled turn's "Seems stuck" (#249), else a working agent's status.
pub(crate) fn row_activity(row: &clarp_core::roster::AgentRow, clock: clarp_core::availability::Clock) -> String {
    if let Some(line) = row.availability.as_ref().and_then(|a| clarp_core::availability::line(a, clock)) {
        line
    } else if row.stalled_since.is_some() {
        clarp_core::stall::row_status()
    } else if row.busy && !row.status_text.is_empty() {
        one_line(&row.status_text)
    } else {
        String::new()
    }
}

/// What an explorer row shows running: (sub-agents and helpers, background
/// processes). A helper is both a running child and its mirror job, so it
/// counts once; `nested` is the unfinished helpers listed under the row
/// (a finished one stays listed while its "helpers done" line is open).
pub(crate) fn running_work(chat: &ChatRow, nested: i32) -> (i32, i32) {
    let helpers = chat.sub_agents.max(chat.children).max(nested).max(0);
    (helpers, (chat.jobs - chat.sub_agents).max(0))
}


/// Only web and mail links open, in the desktop's browser; tests record
/// them to `CLARP_TEST_OPEN_URL` instead.
pub(crate) fn open_link(url: &str) {
    open_url(url, false);
}

/// An HTML artifact's loopback page, in a browser window of its own (see
/// `platform::opener`): a tab in the browser's last window could take the
/// compositor, and Clarp with it, to another workspace.
pub(crate) fn open_page(url: &str) {
    open_url(url, true);
}

fn open_url(url: &str, own_window: bool) {
    let openable = url.starts_with("https://") || url.starts_with("http://") || url.starts_with("mailto:");
    if !openable {
        eprintln!("clarp-slint: not opening {url}: only web and mail links open");
        return;
    }
    // Settings → Opening links: copy the address instead.
    let copy = crate::app().is_some_and(|app| app.engine.try_borrow().is_ok_and(|e| clarp_core::prefs::choice_of(e.settings(), "linkopen") == "copy"));
    if copy {
        if let Err(error) = crate::platform::clipboard::copy(url) {
            eprintln!("clarp-slint: could not copy {url}: {error}");
        }
        return;
    }
    // Empty: open for real (the artifact-open check runs a fake browser).
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(path) = std::env::var_os("CLARP_TEST_OPEN_URL").filter(|p| !p.is_empty()) {
        use std::io::Write;
        let written = std::fs::OpenOptions::new().create(true).append(true).open(&path).and_then(|mut f| writeln!(f, "{url}"));
        if let Err(error) = written {
            eprintln!("clarp-slint: could not record {url}: {error}");
        }
        return;
    }
    crate::platform::opener::open(url, own_window);
}

const ATTACHMENT_THUMB_CAP: usize = 32;
type AttachmentThumbKey = (String, u128, u64);

thread_local! {
    static ATTACHMENT_THUMBS: std::cell::RefCell<crate::model_sync::LruCache<AttachmentThumbKey, slint::Image>> =
        std::cell::RefCell::new(crate::model_sync::LruCache::new(ATTACHMENT_THUMB_CAP));
}

/// Drops cached composer attachment thumbnails when the window is hidden or occluded.
pub(crate) fn trim_caches() {
    ATTACHMENT_THUMBS.with(|cache| cache.borrow_mut().clear());
}

/// Loads and caches a composer image attachment thumbnail by `(path, mtime, size)`
/// so repeated composer refreshes never re-decode the image from disk on the UI thread.
fn cached_attachment_thumbnail(local: &str) -> slint::Image {
    let path = std::path::Path::new(local);
    let stamp = std::fs::metadata(path).ok().map(|m| {
        let modified = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
        (modified, m.len())
    });
    let Some((modified, len)) = stamp else {
        eprintln!("clarp-slint: no thumbnail for {local}");
        return slint::Image::default();
    };
    let key = (local.to_owned(), modified, len);
    ATTACHMENT_THUMBS.with(|cache| {
        cache.borrow_mut().get_or_insert_with(key, || {
            slint::Image::load_from_path(path).unwrap_or_else(|_| {
                eprintln!("clarp-slint: no thumbnail for {local}");
                slint::Image::default()
            })
        })
    })
}

/// A composer chip; images show a thumbnail of the local file.
pub(crate) fn attachment(value: &serde_json::Value) -> Attachment {
    let text = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_owned();
    let local = if !text("local_source").is_empty() {
        text("local_source")
    } else if value.get("local").and_then(serde_json::Value::as_bool) == Some(true) {
        text("path")
    } else {
        String::new()
    };
    let thumbnail = if text("content_type").starts_with("image/") && !local.is_empty() {
        cached_attachment_thumbnail(&local)
    } else {
        slint::Image::default()
    };
    let status = text("status");
    Attachment {
        id: text("id").into(),
        name: if text("name").is_empty() { "file".into() } else { text("name").into() },
        status: if status.is_empty() { "ready".into() } else { status.into() },
        thumbnail,
    }
}

/// Picks files to attach to the open chat. The chooser is the desktop's
/// portal dialog, opened off the UI thread; `CLARP_TEST_ATTACH_FILE` names
/// the file instead, so checks never open a chooser.
pub(crate) fn choose_attachment(session: String) {
    use crate::{app, pump_now};
    if session.is_empty() {
        return;
    }
    let attach = move |paths: Vec<std::path::PathBuf>| {
        let Some(app) = app() else { return };
        for path in paths {
            app.engine.borrow_mut().attach_file(&session, &path);
        }
        pump_now(&app);
    };
    #[cfg(any(debug_assertions, feature = "e2e"))]
    if let Some(path) = std::env::var_os("CLARP_TEST_ATTACH_FILE") {
        attach(vec![path.into()]);
        return;
    }
    let spawned = std::thread::Builder::new().name("attach-dialog".into()).spawn(move || {
        // i18n: composer, title of the system file dialog for attaching files (imperative)
        let title = clarp_core::tr!("Attach files");
        let chosen = rfd::FileDialog::new().set_title(title).pick_files().unwrap_or_default();
        if chosen.is_empty() {
            return;
        }
        if let Err(error) = slint::invoke_from_event_loop(move || attach(chosen)) {
            eprintln!("clarp-slint: dropped the chosen files: {error}");
        }
    });
    if let Err(error) = spawned {
        eprintln!("clarp-slint: cannot open the attach dialog: {error}");
    }
}
