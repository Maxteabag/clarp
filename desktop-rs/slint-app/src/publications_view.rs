//! An agent's publications (`clarp_engine::publications`): everything it
//! published, newest first, a kind at a time if chosen. Images open in the
//! full-size viewer, which moves between the list's images; recordings and
//! films play in the in-app player (`playback`), from the agent's own Host
//! with that Host's token; everything else opens as its card would
//! (`artifacts_view::open`): a report in the report viewer, a form in the
//! browser, a file downloaded and opened, a decision answered in its chat.
//!
//! The panel is its own overlay. Opened from the profile, closing it goes
//! back there; a viewer opened from it comes back to it.

use std::cell::RefCell;
use std::rc::Rc;

use clarp_engine::Change;
use clarp_engine::publications::{Kind, Publication};
use slint::ComponentHandle;

use crate::{App, AppWindow, MessageImage, PublicationFilter, PublicationRow, PublicationsBridge, commands};
use clarp_core::tr;

// i18n-screen: artifacts

pub const OVERLAY: &str = "publications";

/// The longest side a list tile's picture is decoded to.
const THUMB_SIDE: u32 = 160;
/// The longest side the viewer's picture is decoded to.
const FULL_SIDE: u32 = 2560;
/// Rows PageUp and PageDown move.
const PAGE_ROWS: i32 = 8;

#[derive(Default)]
struct Panel {
    session: String,
    /// The key the keyboard is on (kept across pages and reloads).
    selected: String,
    /// It was opened over the profile: closing goes back there.
    from_profile: bool,
    /// A viewer it opened (a report) comes back to it when closed.
    returning: bool,
    /// What the list shows now, in order.
    shown: Vec<Publication>,
    /// The viewer's images (keys), and which one shows.
    viewer: Vec<String>,
    /// Artifact id armed for two-step deletion in this panel.
    armed_delete: Option<String>,
}

/// A decoded picture, or its decode still running.
#[derive(Clone)]
enum Picture {
    Decoding,
    Ready(slint::Image),
    Failed,
}

/// Bounded LRU caps for decoded gallery thumbnails and full-size viewer images.
const THUMB_CACHE_CAP: usize = 256;
const FULL_CACHE_CAP: usize = 16;

thread_local! {
    static PANEL: RefCell<Panel> = RefCell::default();
    /// (file URL, side) -> thumbnail picture (bounded LRU).
    static THUMB_PICTURES: RefCell<crate::model_sync::LruCache<(String, u32), Picture>> =
        RefCell::new(crate::model_sync::LruCache::new(THUMB_CACHE_CAP));
    /// (file URL, side) -> full-size viewer picture (bounded LRU).
    static FULL_PICTURES: RefCell<crate::model_sync::LruCache<(String, u32), Picture>> =
        RefCell::new(crate::model_sync::LruCache::new(FULL_CACHE_CAP));
    /// Coalesces bursts of decoded thumbnail completions into one `fill()` per
    /// event-loop turn instead of rebuilding the gallery once per thumbnail.
    static FILL_QUEUED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn schedule_fill() {
    if FILL_QUEUED.with(|q| q.replace(true)) {
        return;
    }
    let _ = slint::invoke_from_event_loop(|| {
        FILL_QUEUED.with(|q| q.set(false));
        if let (Some(app), Some(window)) = (crate::app(), crate::window())
            && is_open(&app)
        {
            fill(&app, &window);
        }
    });
}

fn picture_get(key: &(String, u32)) -> Option<Picture> {
    if key.1 > THUMB_SIDE {
        FULL_PICTURES.with(|p| p.borrow_mut().get_cloned(key))
    } else {
        THUMB_PICTURES.with(|p| p.borrow_mut().get_cloned(key))
    }
}

fn picture_insert(key: (String, u32), picture: Picture) {
    let evictable = |p: &Picture| !matches!(p, Picture::Decoding);
    if key.1 > THUMB_SIDE {
        FULL_PICTURES.with(|p| p.borrow_mut().insert_with_evict(key, picture, evictable));
    } else {
        THUMB_PICTURES.with(|p| p.borrow_mut().insert_with_evict(key, picture, evictable));
    }
}

pub fn is_open(app: &App) -> bool {
    *app.overlay.borrow() == OVERLAY
}

/// Drops decoded gallery thumbnails and full-size viewer images when the
/// Publications overlay is not open and the window is hidden or occluded.
pub(crate) fn trim_caches(app: &App) {
    if is_open(app) {
        return;
    }
    THUMB_PICTURES.with(|cache| cache.borrow_mut().retain(|_, p| matches!(p, Picture::Decoding)));
    FULL_PICTURES.with(|cache| cache.borrow_mut().retain(|_, p| matches!(p, Picture::Decoding)));
}

pub fn session() -> String {
    PANEL.with(|p| p.borrow().session.clone())
}

/// Opens `session`'s publications from the top.
pub fn open(app: &Rc<App>, window: &AppWindow, session: &str) {
    if session.is_empty() || session.starts_with("pair:") {
        return;
    }
    let from_profile = *app.overlay.borrow() == "profile";
    PANEL.with(|p| {
        let mut panel = p.borrow_mut();
        if panel.session != session {
            panel.selected.clear();
        }
        panel.session = session.to_owned();
        panel.from_profile = from_profile;
        panel.returning = false;
        panel.viewer.clear();
    });
    let bridge = window.global::<PublicationsBridge>();
    close_player(window);
    bridge.set_viewing(-1);
    bridge.set_selected(0);
    app.engine.borrow_mut().load_publications(session);
    commands::open_overlay(app, window, OVERLAY);
    crate::pump_now(app);
    fill(app, window);
}

/// Escape: the viewer first, then the panel (back to the profile when it
/// was opened from there).
pub fn close(app: &App, window: &AppWindow) {
    let bridge = window.global::<PublicationsBridge>();
    if bridge.get_playing() {
        close_player(window);
        return;
    }
    if bridge.get_viewing() >= 0 {
        close_image(window);
        return;
    }
    let from_profile = PANEL.with(|p| {
        let mut panel = p.borrow_mut();
        panel.returning = false;
        std::mem::take(&mut panel.from_profile)
    });
    crate::model_sync::clear_model_rc(&bridge.get_rows(), |m| bridge.set_rows(m));
    crate::model_sync::clear_model_rc(&bridge.get_images(), |m| bridge.set_images(m));
    if from_profile && !crate::profile_view::session().is_empty() {
        crate::profile_view::resume(app, window);
    } else {
        commands::close_overlay(app, window);
    }
}

/// A viewer it opened was closed (`commands::close_overlay`): the panel
/// shows again, with the keyboard. False when it opened none.
pub fn give_back(app: &App, window: &AppWindow, closed: &str) -> bool {
    if closed == OVERLAY || !PANEL.with(|p| std::mem::take(&mut p.borrow_mut().returning)) {
        return false;
    }
    // The viewer's own way back to the chat is not taken.
    let _ = crate::artifacts_view::take_return();
    commands::open_overlay(app, window, OVERLAY);
    fill(app, window);
    true
}

/// Brings the open panel up to date.
pub fn refresh(app: &App, window: &AppWindow, changes: &[Change]) {
    if !is_open(app) {
        // Closed some other way: what it played stops with it.
        if *app.overlay.borrow() != "report" {
            close_player(window);
        }
        let bridge = window.global::<PublicationsBridge>();
        crate::model_sync::clear_model_rc(&bridge.get_rows(), |m| bridge.set_rows(m));
        crate::model_sync::clear_model_rc(&bridge.get_images(), |m| bridge.set_images(m));
        return;
    }
    // The same agent after a reconnect or a peer Host read anew: its list
    // is read again when this Host lost it or now names another agent.
    if changes.iter().any(|c| matches!(c, Change::Roster | Change::Connection)) {
        let session = session();
        app.engine.borrow_mut().ensure_publications(&session);
    }
    let relevant = changes.iter().any(|c| matches!(c, Change::Publications | Change::Updates | Change::Roster | Change::Connection | Change::Media));
    if relevant {
        // A file or film opened from here lands with the Updates.
        crate::artifacts_view::settle_downloads(app, &session());
        fill(app, window);
    }
}

fn badge(kind: Kind) -> String {
    // Each: a tile's tiny kind badge in the artifacts gallery, at most 4 letters, capitals.
    match kind {
        // i18n: artifacts gallery, tiny badge on a picture tile (abbreviation of image, max 4 letters)
        Kind::Image => tr!("IMG"),
        // i18n: artifacts gallery, tiny badge on a video tile (abbreviation, max 4 letters)
        Kind::Video => tr!("VID"),
        // i18n: artifacts gallery, tiny badge on an audio tile (abbreviation, max 4 letters)
        Kind::Audio => tr!("AUD"),
        // i18n: artifacts gallery, tiny badge on a document tile (abbreviation, max 4 letters)
        Kind::Document => tr!("DOC"),
        // i18n: artifacts gallery, tiny badge on a table or chart tile (max 4 letters)
        Kind::Data => tr!("badge" => "DATA"),
        // i18n: artifacts gallery, tiny badge on a decision or question tile (a question to the user, max 4 letters)
        Kind::Decision => tr!("ASK"),
        Kind::Other => "•••".to_owned(),
    }
}

/// The empty gallery under a kind filter: "No images from this agent".
fn empty_of(kind: Kind) -> String {
    match kind {
        // i18n: artifacts gallery, empty state under the Images filter
        Kind::Image => tr!("No images from this agent"),
        // i18n: artifacts gallery, empty state under the Videos filter
        Kind::Video => tr!("No videos from this agent"),
        // i18n: artifacts gallery, empty state under the Audio filter
        Kind::Audio => tr!("No audio from this agent"),
        // i18n: artifacts gallery, empty state under the Documents filter
        Kind::Document => tr!("No documents from this agent"),
        // i18n: artifacts gallery, empty state under the Data filter (tables and charts)
        Kind::Data => tr!("No data from this agent"),
        // i18n: artifacts gallery, empty state under the Decisions filter
        Kind::Decision => tr!("No decisions from this agent"),
        // i18n: artifacts gallery, empty state under the Other filter
        Kind::Other => tr!("No other artifacts from this agent"),
    }
}

fn kind_word(item: &Publication) -> String {
    match item.kind {
        // i18n: artifacts gallery, a tile's kind (noun)
        Kind::Image => tr!("Image"),
        // i18n: artifacts gallery, a tile's kind (noun)
        Kind::Video => tr!("Video"),
        // i18n: artifacts gallery, filter chip: audio files (noun)
        Kind::Audio => tr!("Audio"),
        // i18n: artifacts gallery, filter chip: tables and charts (noun)
        Kind::Data => tr!("Data"),
        // i18n: artifacts gallery, a tile's kind: a question to the user (noun)
        Kind::Decision if item.artifact_type == "question" => tr!("Question"),
        // i18n: artifacts gallery, a tile's kind: a decision to make (noun)
        Kind::Decision => tr!("Decision"),
        _ if !item.artifact_type.is_empty() => {
            let words = item.artifact_type.replace('_', " ");
            let mut chars = words.chars();
            chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
        }
        // i18n: file card, the file's kind when neither its name nor its type says one (noun)
        _ => tr!("File"),
    }
}

/// When, in the reader's time and language: "14:05" today, "Nov 26
/// 14:05" this year, "Nov 26, 2025" before.
fn when(ms: i64) -> String {
    use chrono::{Datelike, Local, TimeZone};
    use clarp_core::i18n::{self, format};
    let Some(at) = Local.timestamp_millis_opt(ms).single().filter(|_| ms > 0) else { return String::new() };
    let now = Local::now();
    let tag = i18n::current();
    let time = || format::time(tag, at.time(), format::Clock::H24);
    if at.date_naive() == now.date_naive() {
        time()
    } else if at.year() == now.year() {
        format!("{} {}", format::day_month(tag, at.date_naive()), time())
    } else {
        format::date(tag, at.date_naive())
    }
}

/// A cached image file as a picture at most `side` on its longest side,
/// decoded off the UI thread; None while it decodes (the panel fills again
/// when it lands).
fn picture(url: &str, side: u32) -> Picture {
    if url.is_empty() {
        return Picture::Failed;
    }
    let key = (url.to_owned(), side);
    if let Some(found) = picture_get(&key) {
        return found;
    }
    picture_insert(key.clone(), Picture::Decoding);
    let Some(path) = crate::profile_view::file_path(url) else {
        picture_insert(key, Picture::Failed);
        return Picture::Failed;
    };
    crate::platform::runtime::handle().spawn_blocking(move || {
        let pixels = std::fs::read(&path).map_err(|e| e.to_string()).and_then(|bytes| {
            let decoded = image::load_from_memory(&bytes).map_err(|e| e.to_string())?;
            let decoded = if decoded.width().max(decoded.height()) > side { decoded.thumbnail(side, side) } else { decoded };
            let rgba = decoded.into_rgba8();
            Ok(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height()))
        });
        let landed = slint::invoke_from_event_loop(move || {
            let picture = match pixels {
                Ok(pixels) => Picture::Ready(slint::Image::from_rgba8(pixels)),
                Err(error) => {
                    eprintln!("clarp-slint: cannot show {}: {error}", key.0);
                    Picture::Failed
                }
            };
            picture_insert(key, picture);
            schedule_fill();
        });
        if let Err(error) = landed {
            eprintln!("clarp-slint: dropped a decoded picture: {error}");
        }
    });
    Picture::Decoding
}

/// The filters: everything (0), then each kind (1-7).
fn filters(chosen: Option<Kind>) -> Vec<PublicationFilter> {
    // i18n: artifacts gallery, filter chip: every kind (adjective used as a noun)
    let mut all = vec![PublicationFilter { label: tr!("filter" => "All").into(), key: "0".into(), chosen: chosen.is_none() }];
    all.extend(Kind::ALL.iter().enumerate().map(|(index, kind)| PublicationFilter {
        label: kind.label().into(),
        key: (index + 1).to_string().into(),
        chosen: chosen == Some(*kind),
    }));
    all
}

fn fill(app: &App, window: &AppWindow) {
    let session = session();
    if session.is_empty() {
        return;
    }
    let bridge = window.global::<PublicationsBridge>();
    let engine = app.engine.borrow();
    let state = engine.publications_state(&session);
    let shown: Vec<Publication> = engine.publications(&session).iter().filter(|item| state.kind.is_none_or(|kind| item.kind == kind)).cloned().collect();
    let armed = PANEL.with(|p| p.borrow().armed_delete.clone());
    let rows: Vec<PublicationRow> = shown
        .iter()
        .map(|item| {
            let source = if item.kind == Kind::Image { engine.publication_image(&session, &item.asset_id).unwrap_or_default().to_owned() } else { String::new() };
            let thumb = if source.is_empty() { None } else { Some(picture(&source, THUMB_SIDE)) };
            let status = if item.artifact_id.is_empty() { "" } else { engine.artifact_status(&item.artifact_id) };
            let detail = [kind_word(item), when(item.created_at), item.summary.clone()].into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" · ");
            let deletable = !item.artifact_id.is_empty() && item.kind != Kind::Decision;
            let confirm_delete = deletable && armed.as_deref() == Some(item.artifact_id.as_str());
            PublicationRow {
                key: item.key.as_str().into(),
                kind: item.kind.name().into(),
                badge: badge(item.kind).into(),
                title: item.title.as_str().into(),
                detail: detail.into(),
                status: status.into(),
                has_thumb: matches!(thumb, Some(Picture::Ready(_))),
                thumb_loading: item.kind == Kind::Image && (source.is_empty() || matches!(thumb, Some(Picture::Decoding))),
                thumb: match thumb {
                    Some(Picture::Ready(image)) => image,
                    _ => slint::Image::default(),
                },
                deletable,
                confirm_delete,
            }
        })
        .collect();
    let name = engine.chat_name(&session);
    let footer = if !state.known {
        // i18n: artifacts gallery footer: the agent's Host is not connected, so nothing is shown
        tr!("Not loaded: this agent's Host is not connected")
    } else if state.loading && shown.is_empty() {
        // i18n: artifacts gallery footer while it loads
        tr!("Loading…")
    } else if shown.is_empty() && !state.has_more {
        match state.kind {
            Some(kind) => empty_of(kind),
            // i18n: artifacts gallery, empty state: the agent has published nothing
            None => tr!("Nothing published by this agent yet"),
        }
    } else if state.loading {
        // i18n: artifacts gallery footer: how many are shown while older ones load; {n} is the count
        tr!("{n} shown · loading older…" | "{n} shown · loading older…" % shown.len())
    } else if state.has_more {
        // i18n: artifacts gallery footer: how many are shown, more exist (End loads them); {n} is the count
        tr!("{n} shown · older ones not loaded yet" | "{n} shown · older ones not loaded yet" % shown.len())
    } else {
        // i18n: artifacts gallery footer: every item is shown; {n} is the count
        tr!("All {n} shown" | "All {n} shown" % shown.len())
    };
    // Each list says for itself what failed; End asks again.
    let error = [
        // i18n: artifacts gallery error: the pictures list stopped loading; {} is the reason (End is the keyboard key)
        (tr!("Images could not be read further: {}. End tries again.", state.media_error), &state.media_error),
        // i18n: artifacts gallery error: the artifacts list stopped loading; {} is the reason (End is the keyboard key)
        (tr!("Artifacts could not be read further: {}. End tries again.", state.artifacts_error), &state.artifacts_error),
    ]
    .into_iter()
    .filter(|(_, why)| !why.is_empty())
    .map(|(line, _)| line)
    .collect::<Vec<_>>()
    .join("\n");
    drop(engine);

    if bridge.get_agent() != name.as_str() {
        bridge.set_agent(name.into());
    }
    crate::model_sync::sync_model_rc(&bridge.get_filters(), filters(state.kind), |m| bridge.set_filters(m));
    if bridge.get_footer() != footer.as_str() {
        bridge.set_footer(footer.into());
    }
    if bridge.get_error() != error.as_str() {
        bridge.set_error(error.into());
    }
    if bridge.get_loading() != state.loading {
        bridge.set_loading(state.loading);
    }
    if bridge.get_has_more() != state.has_more {
        bridge.set_has_more(state.has_more);
    }
    let reduced = crate::profile_view::reduced_motion(app);
    if bridge.get_reduced_motion() != reduced {
        bridge.set_reduced_motion(reduced);
    }
    // The keyboard stays on its item as rows arrive above or below it.
    let selected_key = PANEL.with(|p| p.borrow().selected.clone());
    let at = shown.iter().position(|item| item.key == selected_key).map_or_else(|| bridge.get_selected().clamp(0, (rows.len() as i32 - 1).max(0)), |i| i as i32);
    crate::model_sync::sync_model_rc(&bridge.get_rows(), rows, |m| bridge.set_rows(m));
    let next_selected = if shown.is_empty() { -1 } else { at };
    if bridge.get_selected() != next_selected {
        bridge.set_selected(next_selected);
    }
    PANEL.with(|p| {
        let mut panel = p.borrow_mut();
        panel.selected = shown.get(at.max(0) as usize).map(|item| item.key.clone()).unwrap_or_default();
        panel.shown = shown;
    });
    if bridge.get_viewing() >= 0 {
        show_images(app, window);
    }
}

fn select(window: &AppWindow, index: i32) {
    let bridge = window.global::<PublicationsBridge>();
    let count = PANEL.with(|p| p.borrow().shown.len()) as i32;
    if count == 0 {
        return;
    }
    let index = index.clamp(0, count - 1);
    bridge.set_selected(index);
    PANEL.with(|p| {
        let mut panel = p.borrow_mut();
        let next = panel.shown.get(index as usize).map(|item| item.key.clone()).unwrap_or_default();
        if panel.selected != next {
            panel.armed_delete = None;
        }
        panel.selected = next;
    });
}

fn delete_row(app: &Rc<App>, window: &AppWindow, index: i32) {
    let item = PANEL.with(|p| p.borrow().shown.get(index as usize).cloned());
    let Some(item) = item else { return };
    if item.artifact_id.is_empty() || item.kind == Kind::Decision {
        return;
    }
    let already_armed = PANEL.with(|p| p.borrow().armed_delete.as_deref() == Some(item.artifact_id.as_str()));
    select(window, index);
    if !already_armed {
        PANEL.with(|p| p.borrow_mut().armed_delete = Some(item.artifact_id.clone()));
        fill(app, window);
        return;
    }
    PANEL.with(|p| p.borrow_mut().armed_delete = None);
    let updated_at = {
        let engine = app.engine.borrow();
        engine
            .artifact_by_id(&item.artifact_id)
            .and_then(|v| v.get("updated_at").and_then(|n| n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))))
            .unwrap_or(0)
    };
    app.engine.borrow_mut().discard_artifact(&item.artifact_id, updated_at);
    fill(app, window);
}

fn cancel_delete(app: &App, window: &AppWindow) {
    PANEL.with(|p| p.borrow_mut().armed_delete = None);
    fill(app, window);
}

fn load_older(app: &App) {
    let session = session();
    app.engine.borrow_mut().load_older_publications(&session);
}

fn choose_kind(app: &App, window: &AppWindow, index: i32) {
    let kind = if index <= 0 { None } else { Kind::ALL.get(index as usize - 1).copied() };
    if index > Kind::ALL.len() as i32 {
        return;
    }
    close_player(window);
    let session = session();
    app.engine.borrow_mut().set_publication_kind(&session, kind);
    window.global::<PublicationsBridge>().set_selected(0);
    PANEL.with(|p| p.borrow_mut().selected.clear());
    fill(app, window);
}

// ---- the image viewer ----------------------------------------------------------

/// The viewer's images: the list's, the shown one decoded at full size and
/// the others when they show.
fn show_images(app: &App, window: &AppWindow) {
    let bridge = window.global::<PublicationsBridge>();
    let session = session();
    let viewing = bridge.get_viewing();
    let keys = PANEL.with(|p| p.borrow().viewer.clone());
    let engine = app.engine.borrow();
    let items: Vec<Publication> = keys.iter().filter_map(|key| engine.publications(&session).iter().find(|item| item.key == *key).cloned()).collect();
    let images: Vec<MessageImage> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let source = engine.publication_image(&session, &item.asset_id).unwrap_or_default().to_owned();
            let picture = if index as i32 == viewing && !source.is_empty() { picture(&source, FULL_SIDE) } else { Picture::Decoding };
            MessageImage {
                url: item.media_path().unwrap_or_default().into(),
                alt: item.title.as_str().into(),
                loaded: matches!(picture, Picture::Ready(_)),
                failed: matches!(picture, Picture::Failed),
                foreign: false,
                image: match picture {
                    Picture::Ready(image) => image,
                    _ => slint::Image::default(),
                },
            }
        })
        .collect();
    drop(engine);
    crate::model_sync::sync_model_rc(&bridge.get_images(), images, |m| bridge.set_images(m));
}

/// Opens the list's image at `index` (of the list) in the viewer, among
/// the list's other images.
fn open_image(app: &App, window: &AppWindow, index: usize) {
    let (keys, at) = PANEL.with(|p| {
        let panel = p.borrow();
        let images: Vec<&Publication> = panel.shown.iter().filter(|item| item.kind == Kind::Image).collect();
        let key = panel.shown.get(index).map(|item| item.key.clone()).unwrap_or_default();
        (images.iter().map(|item| item.key.clone()).collect::<Vec<_>>(), images.iter().position(|item| item.key == key))
    });
    let Some(at) = at else { return };
    PANEL.with(|p| p.borrow_mut().viewer = keys);
    let bridge = window.global::<PublicationsBridge>();
    bridge.set_viewing(at as i32);
    show_images(app, window);
}

fn move_image(app: &App, window: &AppWindow, delta: i32) {
    let bridge = window.global::<PublicationsBridge>();
    let count = PANEL.with(|p| p.borrow().viewer.len()) as i32;
    if count == 0 || bridge.get_viewing() < 0 {
        return;
    }
    let next = (bridge.get_viewing() + delta).clamp(0, count - 1);
    bridge.set_viewing(next);
    // The list's cursor follows the picture.
    let key = PANEL.with(|p| p.borrow().viewer.get(next as usize).cloned()).unwrap_or_default();
    if let Some(row) = PANEL.with(|p| p.borrow().shown.iter().position(|item| item.key == key)) {
        select(window, row as i32);
    }
    show_images(app, window);
}

fn close_image(window: &AppWindow) {
    let bridge = window.global::<PublicationsBridge>();
    bridge.set_viewing(-1);
    crate::model_sync::clear_model_rc(&bridge.get_images(), |m| bridge.set_images(m));
    PANEL.with(|p| p.borrow_mut().viewer.clear());
}

// ---- opening -------------------------------------------------------------------

/// Plays a recording or a film in the in-app player, from the agent's own
/// Host (`/media/<asset_id>` read with that Host's token; a paired Host's
/// chat plays from that Host). Only the user's Enter or click gets here,
/// so it starts playing at once.
fn play(app: &App, window: &AppWindow, item: &Publication) {
    let Some(path) = item.media_path() else {
        eprintln!("clarp-slint: {} names no published file to play", item.key);
        return;
    };
    let kind = if item.kind == Kind::Video { crate::playback::Kind::Video } else { crate::playback::Kind::Audio };
    crate::playback::open(
        app,
        crate::playback::Request {
            key: item.key.clone(),
            session: session(),
            kind,
            path,
            title: item.title.clone(),
            poster: None,
            duration_ms: item.duration_ms,
            autoplay: true,
        },
    );
    window.global::<PublicationsBridge>().set_playing(true);
}

/// Ends what the panel plays.
fn close_player(window: &AppWindow) {
    let bridge = window.global::<PublicationsBridge>();
    if bridge.get_playing() {
        crate::playback::close();
        bridge.set_playing(false);
    }
}

/// The window's key (a keyboard-map chord) as the player reads it: the
/// key's text and Shift.
fn player_key(chord: &str) -> Option<(String, bool)> {
    use slint::platform::Key;
    let (shift, key) = chord.strip_prefix("Shift+").map_or((false, chord), |rest| (true, rest));
    let named = |k: Key| slint::SharedString::from(k).to_string();
    let text = match key {
        "Space" => " ".to_owned(),
        "Escape" => named(Key::Escape),
        "Left" => named(Key::LeftArrow),
        "Right" => named(Key::RightArrow),
        "Up" => named(Key::UpArrow),
        "Down" => named(Key::DownArrow),
        "Home" => named(Key::Home),
        "End" => named(Key::End),
        letter if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic() => letter.to_ascii_lowercase(),
        _ => return None,
    };
    Some((text, shift))
}

/// Enter on the row at `index`.
fn activate(app: &App, window: &AppWindow, index: i32) {
    let Some(item) = PANEL.with(|p| p.borrow().shown.get(index.max(0) as usize).cloned()) else { return };
    select(window, index);
    match item.kind {
        Kind::Image => open_image(app, window, index as usize),
        Kind::Video | Kind::Audio => play(app, window, &item),
        _ if item.artifact_id.is_empty() => {}
        // A decision is answered in its chat, with the keyboard on it.
        Kind::Decision => {
            let session = session();
            PANEL.with(|p| {
                let mut panel = p.borrow_mut();
                panel.from_profile = false;
                panel.returning = false;
            });
            commands::close_overlay(app, window);
            if app.engine.borrow().selected_session() != session {
                app.engine.borrow_mut().select(&session);
            }
            crate::artifacts_view::open(app, window, &item.artifact_id);
        }
        _ => {
            crate::artifacts_view::open(app, window, &item.artifact_id);
            // A viewer over it (a report) comes back here when closed.
            let over = app.overlay.borrow().clone();
            PANEL.with(|p| p.borrow_mut().returning = !over.is_empty() && over != OVERLAY);
        }
    }
    if is_open(app) {
        fill(app, window);
    }
}

// ---- the keyboard --------------------------------------------------------------

/// The hints the shortcut bar shows while the panel has the keyboard.
pub fn hints(window: &AppWindow) -> Vec<crate::Hint> {
    let bridge = window.global::<PublicationsBridge>();
    // Shortcut bar labels in the artifacts gallery; the keys beside them stay as they are.
    let pairs: Vec<(&str, String)> = if bridge.get_playing() {
        vec![
            // i18n: artifacts gallery video player, shortcut bar label: Space plays or pauses (imperative)
            ("Space", tr!("Play/pause")),
            // i18n: artifacts gallery video player, shortcut bar label: arrows jump 5 seconds
            ("←/→", tr!("{} s", 5)),
            // i18n: artifacts gallery video player, shortcut bar label: J/L jump 10 seconds
            ("J/L", tr!("{} s", 10)),
            // i18n: artifacts gallery video player, shortcut bar label: M mutes the sound (imperative verb)
            ("M", tr!("verb" => "Mute")),
            // i18n: artifacts gallery video player, shortcut bar label: F toggles full screen (noun)
            ("F", tr!("Fullscreen")),
            // i18n: shortcut bar label: Esc closes the panel (imperative verb)
            ("Esc", tr!("verb" => "Close")),
        ]
    } else if bridge.get_viewing() >= 0 {
        vec![
            // i18n: artifacts gallery picture viewer, shortcut bar label: arrows show the previous or next picture
            ("←/→", tr!("Previous / next")),
            // i18n: shortcut bar label: Esc goes back (imperative)
            ("Esc", tr!("verb" => "Back")),
        ]
    } else {
        vec![
            // i18n: artifacts gallery, shortcut bar label: J/K move the selection (imperative verb)
            ("J/K", tr!("verb" => "Move")),
            // i18n: artifacts gallery, shortcut bar label: Enter opens the selected item (imperative verb)
            ("Enter", tr!("verb" => "Open")),
            // i18n: artifacts gallery, shortcut bar label: 0-7 pick the kind filter (noun)
            ("0-7", tr!("filter" => "Kind")),
            // i18n: artifacts gallery, shortcut bar label: End loads older items (adjective as a short hint)
            ("End", tr!("Older")),
            // i18n: artifacts gallery, shortcut bar label: R reads the list again (imperative verb)
            ("R", tr!("verb" => "Reload")),
            // i18n: shortcut bar label: Esc closes the panel (imperative verb)
            ("Esc", tr!("verb" => "Close")),
        ]
    };
    pairs.into_iter().map(|(keys, label)| crate::Hint { keys: keys.into(), label: label.into() }).collect()
}

/// A key while the panel shows; false for one it leaves alone.
pub fn key(app: &Rc<App>, window: &AppWindow, chord: &str) -> bool {
    let bridge = window.global::<PublicationsBridge>();
    if bridge.get_playing() {
        // The player's keys; Escape leaves its fullscreen first, then closes it.
        let used = player_key(chord).is_some_and(|(text, shift)| crate::playback::key_pressed(&text, shift));
        if !used && matches!(chord, "Escape" | "Q" | "Backspace") {
            close_player(window);
        }
        if !crate::playback::active() {
            bridge.set_playing(false);
        }
        return true;
    }
    if bridge.get_viewing() >= 0 {
        match chord {
            "Left" | "H" | "K" | "Up" | "PageUp" => move_image(app, window, -1),
            "Right" | "L" | "J" | "Down" | "PageDown" | "Space" => move_image(app, window, 1),
            "Home" => move_image(app, window, -i32::MAX / 2),
            "End" | "Shift+G" => move_image(app, window, i32::MAX / 2),
            "Escape" | "Q" | "Return" | "Backspace" => close_image(window),
            // The viewer keeps every other key.
            _ => {}
        }
        return true;
    }
    let count = PANEL.with(|p| p.borrow().shown.len()) as i32;
    let at = bridge.get_selected();
    let has_more = app.engine.borrow().publications_state(&session()).has_more;
    match chord {
        "Down" | "J" => {
            if at + 1 >= count && has_more {
                load_older(app);
            }
            select(window, at + 1);
        }
        "Up" | "K" => select(window, at - 1),
        "PageDown" => {
            if at + PAGE_ROWS >= count && has_more {
                load_older(app);
            }
            select(window, at + PAGE_ROWS);
        }
        "PageUp" => select(window, at - PAGE_ROWS),
        "Home" | "G" => select(window, 0),
        "End" | "Shift+G" => {
            if has_more {
                load_older(app);
            }
            select(window, count - 1);
        }
        "Return" | "O" | "Space" => activate(app, window, at),
        "Delete" => delete_row(app, window, at),
        "R" | "F5" => {
            close_player(window);
            let session = session();
            app.engine.borrow_mut().load_publications(&session);
        }
        "Tab" | "Shift+Tab" => {
            let chosen = app.engine.borrow().publications_state(&session()).kind;
            let now = chosen.and_then(|kind| Kind::ALL.iter().position(|k| *k == kind)).map_or(0, |i| i as i32 + 1);
            let total = Kind::ALL.len() as i32 + 1;
            let next = if chord == "Tab" { (now + 1) % total } else { (now + total - 1) % total };
            choose_kind(app, window, next);
        }
        "Escape" | "Q" | "Backspace" => {
            let had_armed = PANEL.with(|p| p.borrow_mut().armed_delete.take().is_some());
            if had_armed {
                fill(app, window);
            } else {
                close(app, window);
            }
        }
        digit if digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit() => {
            let index = i32::from(digit.as_bytes()[0] - b'0');
            if index > Kind::ALL.len() as i32 {
                return false;
            }
            choose_kind(app, window, index);
        }
        _ => return false,
    }
    crate::pump_now(app);
    true
}

/// Connects the panel's commands.
pub fn wire(window: &AppWindow) {
    fn with(act: impl FnOnce(&Rc<App>, &AppWindow)) {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            act(&app, &window);
            crate::pump_now(&app);
        }
    }
    let bridge = window.global::<PublicationsBridge>();
    bridge.on_close(|| with(|app, window| close(app, window)));
    bridge.on_open(|session| with(|app, window| open(app, window, &session)));
    bridge.on_choose_filter(|index| with(|app, window| choose_kind(app, window, index)));
    bridge.on_activate(|index| with(|app, window| activate(app, window, index)));
    bridge.on_delete(|index| with(|app, window| delete_row(app, window, index)));
    bridge.on_cancel_delete(|| with(|app, window| cancel_delete(app, window)));
    bridge.on_load_older(|| with(|app, _| load_older(app)));
    bridge.on_reload(|| {
        with(|app, window| {
            close_player(window);
            let session = session();
            app.engine.borrow_mut().load_publications(&session);
        })
    });
    bridge.on_move_image(|delta| with(|app, window| move_image(app, window, delta)));
    bridge.on_close_image(|| with(|_, window| close_image(window)));
    bridge.on_close_player(|| with(|_, window| close_player(window)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_number_every_kind_after_all() {
        let all = filters(Some(Kind::Audio));
        assert_eq!(all.len(), Kind::ALL.len() + 1);
        assert_eq!(all[0].key, "0");
        assert!(!all[0].chosen);
        assert_eq!(all.iter().filter(|f| f.chosen).count(), 1);
        assert_eq!(all[3].label, "Audio");
        assert!(all[3].chosen);
    }

    #[test]
    fn a_file_without_an_artifact_type_is_a_file() {
        let item = Publication { kind: Kind::Document, ..Publication::default() };
        assert_eq!(kind_word(&item), "File");
        let item = Publication { kind: Kind::Other, artifact_type: "code_change".into(), ..Publication::default() };
        assert_eq!(kind_word(&item), "Code change");
    }
}
