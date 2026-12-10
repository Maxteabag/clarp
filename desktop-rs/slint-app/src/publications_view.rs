//! An agent's publications (`clarp_engine::publications`): everything it
//! published, newest first, a kind at a time if chosen. Pure row/filter/footer
//! projection and shortcut hints live in [`clarp_presenter::publications`]; this
//! module holds the Slint bridge bindings, thumbnail decode LRU, and media player hooks.

use std::cell::RefCell;
use std::rc::Rc;

use clarp_engine::Change;
use clarp_engine::publications::{Kind, Publication};
use clarp_presenter::publications as presenter;
use slint::ComponentHandle;

use crate::{App, AppWindow, MessageImage, PublicationFilter, PublicationRow, PublicationsBridge, commands};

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
    selected: String,
    from_profile: bool,
    returning: bool,
    shown: Vec<Publication>,
    viewer: Vec<String>,
    armed_delete: Option<String>,
}

#[derive(Clone)]
enum Picture {
    Decoding,
    Ready(slint::Image),
    Failed,
}

const THUMB_CACHE_CAP: usize = 256;
const FULL_CACHE_CAP: usize = 16;

thread_local! {
    static PANEL: RefCell<Panel> = RefCell::default();
    static THUMB_PICTURES: RefCell<crate::model_sync::LruCache<(String, u32), Picture>> =
        RefCell::new(crate::model_sync::LruCache::new(THUMB_CACHE_CAP));
    static FULL_PICTURES: RefCell<crate::model_sync::LruCache<(String, u32), Picture>> =
        RefCell::new(crate::model_sync::LruCache::new(FULL_CACHE_CAP));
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

pub fn give_back(app: &App, window: &AppWindow, closed: &str) -> bool {
    if closed == OVERLAY || !PANEL.with(|p| std::mem::take(&mut p.borrow_mut().returning)) {
        return false;
    }
    let _ = crate::artifacts_view::take_return();
    commands::open_overlay(app, window, OVERLAY);
    fill(app, window);
    true
}

pub fn refresh(app: &App, window: &AppWindow, changes: &[Change]) {
    if !is_open(app) {
        if *app.overlay.borrow() != "report" {
            close_player(window);
        }
        let bridge = window.global::<PublicationsBridge>();
        crate::model_sync::clear_model_rc(&bridge.get_rows(), |m| bridge.set_rows(m));
        crate::model_sync::clear_model_rc(&bridge.get_images(), |m| bridge.set_images(m));
        return;
    }
    if changes.iter().any(|c| matches!(c, Change::Roster | Change::Connection)) {
        let session = session();
        app.engine.borrow_mut().ensure_publications(&session);
    }
    let relevant = changes.iter().any(|c| {
        matches!(
            c,
            Change::Publications | Change::Updates | Change::Roster | Change::Connection | Change::Media
        )
    });
    if relevant {
        crate::artifacts_view::settle_downloads(app, &session());
        fill(app, window);
    }
}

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
        let pixels = std::fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| {
                let decoded = image::load_from_memory(&bytes).map_err(|e| e.to_string())?;
                let decoded = if decoded.width().max(decoded.height()) > side {
                    decoded.thumbnail(side, side)
                } else {
                    decoded
                };
                let rgba = decoded.into_rgba8();
                Ok(slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    rgba.as_raw(),
                    rgba.width(),
                    rgba.height(),
                ))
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

fn fill(app: &App, window: &AppWindow) {
    let session = session();
    if session.is_empty() {
        return;
    }
    let bridge = window.global::<PublicationsBridge>();
    let armed = PANEL.with(|p| p.borrow().armed_delete.clone());
    let proj = {
        let engine = app.engine.borrow();
        presenter::project_publications(&*engine, &session, armed.as_deref())
    };
    let rows: Vec<PublicationRow> = proj
        .rows
        .into_iter()
        .map(|row| {
            let thumb = if row.image_source.is_empty() {
                None
            } else {
                Some(picture(&row.image_source, THUMB_SIDE))
            };
            PublicationRow {
                key: row.key.into(),
                kind: row.kind.into(),
                badge: row.badge.into(),
                title: row.title.into(),
                detail: row.detail.into(),
                status: row.status.into(),
                has_thumb: matches!(thumb, Some(Picture::Ready(_))),
                thumb_loading: row.is_image
                    && (row.image_source.is_empty() || matches!(thumb, Some(Picture::Decoding))),
                thumb: match thumb {
                    Some(Picture::Ready(image)) => image,
                    _ => slint::Image::default(),
                },
                deletable: row.deletable,
                confirm_delete: row.confirm_delete,
            }
        })
        .collect();
    let filter_rows: Vec<PublicationFilter> = proj
        .filters
        .into_iter()
        .map(|f| PublicationFilter {
            label: f.label.into(),
            key: f.key.into(),
            chosen: f.chosen,
        })
        .collect();

    if bridge.get_agent() != proj.agent.as_str() {
        bridge.set_agent(proj.agent.into());
    }
    crate::model_sync::sync_model_rc(&bridge.get_filters(), filter_rows, |m| {
        bridge.set_filters(m)
    });
    if bridge.get_footer() != proj.footer.as_str() {
        bridge.set_footer(proj.footer.into());
    }
    if bridge.get_error() != proj.error.as_str() {
        bridge.set_error(proj.error.into());
    }
    if bridge.get_loading() != proj.loading {
        bridge.set_loading(proj.loading);
    }
    if bridge.get_has_more() != proj.has_more {
        bridge.set_has_more(proj.has_more);
    }
    let reduced = crate::profile_view::reduced_motion(app);
    if bridge.get_reduced_motion() != reduced {
        bridge.set_reduced_motion(reduced);
    }

    let selected_key = PANEL.with(|p| p.borrow().selected.clone());
    let next_selected =
        presenter::resolve_selected_index(&proj.shown, &selected_key, bridge.get_selected());
    crate::model_sync::sync_model_rc(&bridge.get_rows(), rows, |m| bridge.set_rows(m));
    if bridge.get_selected() != next_selected {
        bridge.set_selected(next_selected);
    }
    PANEL.with(|p| {
        let mut panel = p.borrow_mut();
        panel.selected = proj
            .shown
            .get(next_selected.max(0) as usize)
            .map(|item| item.key.clone())
            .unwrap_or_default();
        panel.shown = proj.shown;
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
        let next = panel
            .shown
            .get(index as usize)
            .map(|item| item.key.clone())
            .unwrap_or_default();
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
            .and_then(|v| {
                v.get("updated_at")
                    .and_then(|n| n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)))
            })
            .unwrap_or(0)
    };
    app.engine
        .borrow_mut()
        .discard_artifact(&item.artifact_id, updated_at);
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
    let kind = if index <= 0 {
        None
    } else {
        Kind::ALL.get(index as usize - 1).copied()
    };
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

fn show_images(app: &App, window: &AppWindow) {
    let bridge = window.global::<PublicationsBridge>();
    let session = session();
    let viewing = bridge.get_viewing();
    let keys = PANEL.with(|p| p.borrow().viewer.clone());
    let engine = app.engine.borrow();
    let items: Vec<Publication> = keys
        .iter()
        .filter_map(|key| {
            engine
                .publications(&session)
                .iter()
                .find(|item| item.key == *key)
                .cloned()
        })
        .collect();
    let images: Vec<MessageImage> = items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let source = engine
                .publication_image(&session, &item.asset_id)
                .unwrap_or_default()
                .to_owned();
            let picture = if index as i32 == viewing && !source.is_empty() {
                picture(&source, FULL_SIDE)
            } else {
                Picture::Decoding
            };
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

fn open_image(app: &App, window: &AppWindow, index: usize) {
    let (keys, at) = PANEL.with(|p| {
        let panel = p.borrow();
        let images: Vec<&Publication> = panel
            .shown
            .iter()
            .filter(|item| item.kind == Kind::Image)
            .collect();
        let key = panel
            .shown
            .get(index)
            .map(|item| item.key.clone())
            .unwrap_or_default();
        (
            images.iter().map(|item| item.key.clone()).collect::<Vec<_>>(),
            images.iter().position(|item| item.key == key),
        )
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
    let key = PANEL
        .with(|p| p.borrow().viewer.get(next as usize).cloned())
        .unwrap_or_default();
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

fn play(app: &App, window: &AppWindow, item: &Publication) {
    let Some(path) = item.media_path() else {
        eprintln!("clarp-slint: {} names no published file to play", item.key);
        return;
    };
    let kind = if item.kind == Kind::Video {
        crate::playback::Kind::Video
    } else {
        crate::playback::Kind::Audio
    };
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

fn close_player(window: &AppWindow) {
    let bridge = window.global::<PublicationsBridge>();
    if bridge.get_playing() {
        crate::playback::close();
        bridge.set_playing(false);
    }
}

fn player_key(chord: &str) -> Option<(String, bool)> {
    use slint::platform::Key;
    let (shift, key) = chord
        .strip_prefix("Shift+")
        .map_or((false, chord), |rest| (true, rest));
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
        letter if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic() => {
            letter.to_ascii_lowercase()
        }
        _ => return None,
    };
    Some((text, shift))
}

fn activate(app: &App, window: &AppWindow, index: i32) {
    let Some(item) = PANEL.with(|p| p.borrow().shown.get(index.max(0) as usize).cloned()) else {
        return;
    };
    select(window, index);
    match item.kind {
        Kind::Image => open_image(app, window, index as usize),
        Kind::Video | Kind::Audio => play(app, window, &item),
        _ if item.artifact_id.is_empty() => {}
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
            let over = app.overlay.borrow().clone();
            PANEL.with(|p| p.borrow_mut().returning = !over.is_empty() && over != OVERLAY);
        }
    }
    if is_open(app) {
        fill(app, window);
    }
}

// ---- the keyboard --------------------------------------------------------------

pub fn hints(window: &AppWindow) -> Vec<crate::Hint> {
    let bridge = window.global::<PublicationsBridge>();
    presenter::shortcut_hints(bridge.get_playing(), bridge.get_viewing() >= 0)
        .into_iter()
        .map(|(keys, label)| crate::Hint {
            keys: keys.into(),
            label: label.into(),
        })
        .collect()
}

pub fn key(app: &Rc<App>, window: &AppWindow, chord: &str) -> bool {
    let bridge = window.global::<PublicationsBridge>();
    if bridge.get_playing() {
        let used =
            player_key(chord).is_some_and(|(text, shift)| crate::playback::key_pressed(&text, shift));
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
            let next = presenter::cycle_kind_index(chosen, chord == "Tab");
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
