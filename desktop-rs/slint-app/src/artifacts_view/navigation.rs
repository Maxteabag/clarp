//! Keyboard card navigation, viewport seeking, live toggles, and lightbox stepping.

use std::time::{Duration, Instant};

use clarp_core::tr;
use clarp_engine::Change;
use slint::{ComponentHandle, Model};

use crate::{App, AppWindow, ArtifactBridge};

use super::pictures::upgrade_picture_for_lightbox;
use super::*;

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
pub(super) fn card_shown(id: &str, x: f32, top: f32, width: f32, height: f32, view_top: f32, view_bottom: f32) {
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
    pub(super) static TILE: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
    /// A viewer opened from the chat's keyboard: closing it goes back there.
    pub(super) static RETURN_TO_CHAT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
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
    let report = window.global::<crate::ReportBridge>();
    report.set_image_view_count(images.len() as i32);
    report.set_image_view_index(index);
    let session = app.active_session();
    let host = app.engine.borrow().transcript_image_host(&session).map(str::to_owned);
    if let Some(host) = host.as_deref() {
        for image in &images {
            upgrade_picture_for_lightbox(app, &session, host, &image.url);
        }
    }
    crate::model_sync::sync_model_rc(&report.get_image_view_images(), images, |m| report.set_image_view_images(m));
    crate::commands::open_overlay(app, window, "image");
    RETURN_TO_CHAT.with(|r| r.set(true));
    window.invoke_focus_image_view();
    app.refresh(&[Change::Updates]);
}

/// Left/Right in the enlarged image: the gallery's next or previous picture
/// (the gallery's tile follows).
pub fn image_view_moved(app: &App, window: &AppWindow, delta: i32) {
    let report = window.global::<crate::ReportBridge>();
    let index = (report.get_image_view_index() + delta).clamp(0, (report.get_image_view_count() - 1).max(0));
    report.set_image_view_index(index);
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
pub(super) fn hint_clicked(app: &App, window: &AppWindow, id: &str, action: &str) {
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
pub(super) fn seek_tick(app: &App) -> bool {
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
