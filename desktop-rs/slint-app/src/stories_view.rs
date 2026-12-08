//! Clarp Stories viewer and media loader over `clarp_core::stories` and `Engine`.
//!
//! Handles opening the multi-segment Story viewer overlay from a ringed avatar
//! (sidebar, overview) or Updates Stories strip, auto-advancing segments with a
//! smooth progress bar, Left/Right/Space/Esc keyboard navigation, asynchronous
//! authenticated media decoding (images, animated GIFs, video posters), opening
//! video clips in the desktop's player, quick replies, and automatic mark-seen.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use clarp_core::stories::{StepOutcome, StoryMediaKind, StorySlide, StoryViewerNavigator};
use clarp_engine::Change;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::model_sync::LruCache;
use crate::{App, AppWindow, StorySegmentBar, StoryViewerBridge, commands, pump_now};
use clarp_core::tr;

pub const OVERLAY: &str = "stories";

const TICK_MS: u64 = 50;
const MEDIA_CACHE_CAP: usize = 32;
const MAX_DECODE_DIMENSION: u32 = 1600;

struct CachedMedia {
    frames: Vec<(slint::Image, Duration)>,
}

struct PendingFetch {
    session: String,
    artifact_id: String,
    purpose: &'static str,
    file_name: String,
    slide_id: String,
}

struct ViewerState {
    navigator: Option<StoryViewerNavigator>,
    paused: bool,
    progress: f64,
    timer: Option<slint::Timer>,
    gif_frame: usize,
    gif_elapsed: Duration,
    toast_until: Option<Instant>,
    cache: LruCache<String, Result<CachedMedia, String>>,
    fetching: HashMap<String, PendingFetch>,
    decoding: HashSet<String>,
}

impl Default for ViewerState {
    fn default() -> Self {
        Self {
            navigator: None,
            paused: false,
            progress: 0.0,
            timer: None,
            gif_frame: 0,
            gif_elapsed: Duration::ZERO,
            toast_until: None,
            cache: LruCache::new(MEDIA_CACHE_CAP),
            fetching: HashMap::new(),
            decoding: HashSet::new(),
        }
    }
}

thread_local! {
    static STATE: RefCell<ViewerState> = RefCell::new(ViewerState::default());
}

/// Drops decoded Story images and animated GIF frames when the Stories viewer
/// is closed and the window is hidden or occluded.
pub(crate) fn trim_caches(app: &App) {
    if *app.overlay.borrow() == OVERLAY {
        return;
    }
    STATE.with(|s| s.borrow_mut().cache.clear());
}

fn media_cache_key(session: &str, path: &str) -> String {
    format!("{session}\0{path}")
}

fn format_duration(duration_ms: Option<i64>) -> String {
    let secs = duration_ms.unwrap_or(0) / 1000;
    if secs <= 0 {
        return String::new();
    }
    format!("{}:{:02}", secs / 60, secs % 60)
}

fn host_relative_path(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') && !trimmed.starts_with("//") {
        Some(trimmed)
    } else {
        None
    }
}

/// Wires `StoryViewerBridge` callbacks once when the main window is created.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<StoryViewerBridge>();
    bridge.on_prev(|| with_app(step_prev));
    bridge.on_next(|| with_app(step_next));
    bridge.on_prev_group(|| with_app(step_prev_group));
    bridge.on_next_group(|| with_app(step_next_group));
    bridge.on_toggle_pause(|| with_app(toggle_pause));
    bridge.on_play_video(|| with_app(play_active_video));
    bridge.on_open_link(|| with_app(open_active_link));
    bridge.on_open_chat(|| with_app(open_active_chat));
    bridge.on_send_reply(|text| with_app(|app, window| send_reply(app, window, &text)));
    bridge.on_close(|| with_app(close));
}

fn with_app(act: impl FnOnce(&Rc<App>, &AppWindow)) {
    if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
        act(&app, &window);
    }
}

/// Opens the Story viewer starting on `session`'s active Stories.
pub fn open_for_session(app: &Rc<App>, window: &AppWindow, session: &str) {
    let groups = app.engine.borrow().story_groups();
    if groups.is_empty() || !groups.iter().any(|g| g.session == session) {
        return;
    }
    let navigator = StoryViewerNavigator::new(groups, session);
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.navigator = Some(navigator);
        st.paused = false;
        st.progress = 0.0;
        st.gif_frame = 0;
        st.gif_elapsed = Duration::ZERO;
        st.toast_until = None;
    });
    let bridge = window.global::<StoryViewerBridge>();
    bridge.set_reply_text("".into());
    bridge.set_reply_focused(false);
    bridge.set_sent_toast("".into());
    commands::open_overlay(app, window, OVERLAY);
    window.invoke_focus_story_viewer();
    mark_active_seen_and_render(app, window);
    ensure_timer_running();
}

/// Closes the Story viewer and stops its auto-advance timer.
pub fn close(app: &Rc<App>, window: &AppWindow) {
    stop_timer();
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.navigator = None;
        st.progress = 0.0;
        st.toast_until = None;
    });
    if *app.overlay.borrow() == OVERLAY {
        commands::close_overlay(app, window);
    }
}

/// Called by `commands::close_overlay` when Escape or another overlay closes Stories.
pub fn on_overlay_closed(closed: &str) {
    if closed == OVERLAY {
        stop_timer();
        STATE.with(|s| {
            let mut st = s.borrow_mut();
            st.navigator = None;
            st.progress = 0.0;
            st.toast_until = None;
        });
    }
}

/// Keyboard handling while the Story viewer overlay is open.
pub fn key(app: &Rc<App>, window: &AppWindow, chord: &str) -> bool {
    let bridge = window.global::<StoryViewerBridge>();
    if bridge.get_reply_focused() {
        if chord == "Esc" {
            bridge.set_reply_focused(false);
            window.invoke_focus_story_viewer();
            return true;
        }
        return false;
    }
    match chord {
        "Left" | "H" => {
            step_prev(app, window);
            true
        }
        "Right" | "L" => {
            step_next(app, window);
            true
        }
        "Space" | "P" => {
            toggle_pause(app, window);
            true
        }
        "Esc" => {
            close(app, window);
            true
        }
        _ => false,
    }
}

/// Settles pending Story media downloads whenever `Change::Updates` arrives.
pub fn refresh(app: &App, window: &AppWindow, changes: &[Change]) {
    if !changes.contains(&Change::Updates) {
        return;
    }
    settle_fetches(app, window);
}

fn stop_timer() {
    STATE.with(|s| {
        s.borrow_mut().timer.take();
    });
}

fn ensure_timer_running() {
    STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.timer.is_some() {
            return;
        }
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(TICK_MS), on_tick);
        st.timer = Some(timer);
    });
}

fn on_tick() {
    let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
        stop_timer();
        return;
    };
    if *app.overlay.borrow() != OVERLAY {
        stop_timer();
        return;
    }
    let bridge = window.global::<StoryViewerBridge>();
    let reply_focused = bridge.get_reply_focused();
    let should_advance = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if let Some(until) = st.toast_until
            && Instant::now() >= until
        {
            st.toast_until = None;
            bridge.set_sent_toast("".into());
        }
        let Some(slide) = st.navigator.as_ref().and_then(StoryViewerNavigator::active_slide).cloned() else {
            return false;
        };
        let paused = st.paused || reply_focused;
        // Advance animated GIF frames when loaded.
        if !paused
            && let Some(path) = slide.image_path.as_deref()
        {
            let key = media_cache_key(&slide.session, path);
            let next_image = {
                let st_mut = &mut *st;
                if let Some(Ok(media)) = st_mut.cache.get(&key)
                    && media.frames.len() > 1
                {
                    st_mut.gif_elapsed += Duration::from_millis(TICK_MS);
                    let frame_idx = st_mut.gif_frame % media.frames.len();
                    let delay = media.frames[frame_idx].1;
                    if st_mut.gif_elapsed >= delay {
                        st_mut.gif_elapsed = Duration::ZERO;
                        let next_idx = (frame_idx + 1) % media.frames.len();
                        st_mut.gif_frame = next_idx;
                        Some(media.frames[next_idx].0.clone())
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(image) = next_image {
                bridge.set_media_image(image);
            }
        }
        if paused {
            return false;
        }
        let duration = slide.duration_secs.max(1.0);
        let step = (TICK_MS as f64 / 1000.0) / duration;
        st.progress += step;
        if st.progress >= 1.0 {
            st.progress = 1.0;
            true
        } else {
            update_segment_bars(&window, &st);
            false
        }
    });
    if should_advance {
        step_next(&app, &window);
    }
}

fn step_next(app: &Rc<App>, window: &AppWindow) {
    let outcome = STATE.with(|s| s.borrow_mut().navigator.as_mut().map_or(StepOutcome::Dismiss, StoryViewerNavigator::tap_right));
    apply_outcome(app, window, outcome);
}

fn step_prev(app: &Rc<App>, window: &AppWindow) {
    let outcome = STATE.with(|s| s.borrow_mut().navigator.as_mut().map_or(StepOutcome::Dismiss, StoryViewerNavigator::tap_left));
    apply_outcome(app, window, outcome);
}

fn step_next_group(app: &Rc<App>, window: &AppWindow) {
    let outcome = STATE.with(|s| s.borrow_mut().navigator.as_mut().map_or(StepOutcome::Dismiss, StoryViewerNavigator::next_group));
    apply_outcome(app, window, outcome);
}

fn step_prev_group(app: &Rc<App>, window: &AppWindow) {
    let outcome = STATE.with(|s| s.borrow_mut().navigator.as_mut().map_or(StepOutcome::Dismiss, StoryViewerNavigator::prev_group));
    apply_outcome(app, window, outcome);
}

fn apply_outcome(app: &Rc<App>, window: &AppWindow, outcome: StepOutcome) {
    match outcome {
        StepOutcome::Moved { .. } => {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.progress = 0.0;
                st.gif_frame = 0;
                st.gif_elapsed = Duration::ZERO;
            });
            mark_active_seen_and_render(app, window);
        }
        StepOutcome::RestartCurrentSegment => {
            STATE.with(|s| {
                let mut st = s.borrow_mut();
                st.progress = 0.0;
                st.gif_frame = 0;
                st.gif_elapsed = Duration::ZERO;
                update_segment_bars(window, &st);
            });
        }
        StepOutcome::Dismiss => close(app, window),
    }
}

fn toggle_pause(_app: &Rc<App>, window: &AppWindow) {
    let paused = STATE.with(|s| {
        let mut st = s.borrow_mut();
        st.paused = !st.paused;
        st.paused
    });
    window.global::<StoryViewerBridge>().set_paused(paused);
}

fn active_slide() -> Option<StorySlide> {
    STATE.with(|s| s.borrow().navigator.as_ref().and_then(StoryViewerNavigator::active_slide).cloned())
}

fn play_active_video(app: &Rc<App>, window: &AppWindow) {
    let Some(slide) = active_slide() else { return };
    let Some(video_path) = slide.video_path.as_deref() else { return };
    // Pause auto-advance while the user watches the clip.
    STATE.with(|s| s.borrow_mut().paused = true);
    window.global::<StoryViewerBridge>().set_paused(true);

    if let Some(rel) = host_relative_path(video_path) {
        let key = format!("video:{}:{}", slide.session, slide.artifact_id);
        let already = STATE.with(|s| s.borrow().fetching.contains_key(&key));
        if !already {
            let file_name = if !slide.file_name.is_empty() {
                slide.file_name.clone()
            } else {
                format!("{}.mp4", slide.artifact_id)
            };
            STATE.with(|s| {
                s.borrow_mut().fetching.insert(
                    key,
                    PendingFetch {
                        session: slide.session.clone(),
                        artifact_id: slide.artifact_id.clone(),
                        purpose: "story-video",
                        file_name,
                        slide_id: slide.id.clone(),
                    },
                );
            });
            app.engine
                .borrow_mut()
                .fetch_story_media(&slide.session, &slide.artifact_id, "story-video", rel);
            pump_now(app);
        }
    } else if video_path.starts_with("https://") || video_path.starts_with("http://") {
        crate::open_link(video_path);
    }
}

fn open_active_link(_app: &Rc<App>, _window: &AppWindow) {
    let Some(slide) = active_slide() else { return };
    if let Some(url) = slide.source_url.as_deref()
        && (url.starts_with("https://") || url.starts_with("http://"))
    {
        crate::open_link(url);
    }
}

fn open_active_chat(app: &Rc<App>, window: &AppWindow) {
    let Some(slide) = active_slide() else { return };
    close(app, window);
    if window.get_surface() != "chats" {
        window.set_surface("chats".into());
    }
    app.engine.borrow_mut().select(&slide.session);
    pump_now(app);
}

fn send_reply(app: &Rc<App>, window: &AppWindow, text: &str) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let Some(slide) = active_slide() else { return };
    app.engine.borrow_mut().send_to(&slide.session, trimmed, false);
    pump_now(app);
    let bridge = window.global::<StoryViewerBridge>();
    bridge.set_reply_text("".into());
    bridge.set_reply_focused(false);
    // i18n: story viewer, toast shown briefly after sending a quick reply; {} is the agent's name
    bridge.set_sent_toast(tr!("Sent to {}", slide.agent_name).into());
    STATE.with(|s| {
        s.borrow_mut().toast_until = Some(Instant::now() + Duration::from_millis(1800));
    });
    window.invoke_focus_story_viewer();
}

fn mark_active_seen_and_render(app: &Rc<App>, window: &AppWindow) {
    let snapshot = STATE.with(|s| {
        let st = s.borrow();
        let nav = st.navigator.as_ref()?;
        let group = nav.active_group()?.clone();
        let slide = nav.active_slide()?.clone();
        Some((
            group,
            slide,
            nav.group_index(),
            nav.groups().len(),
            nav.slide_index(),
            st.paused,
        ))
    });
    let Some((group, slide, group_idx, group_count, slide_idx, paused)) = snapshot else {
        return;
    };

    if app.engine.borrow_mut().mark_story_slide_seen(&slide.id) {
        pump_now(app);
    }

    let bridge = window.global::<StoryViewerBridge>();
    bridge.set_session(group.session.as_str().into());
    bridge.set_agent_name(group.agent_name.as_str().into());
    bridge.set_agent_initial(crate::view::initial(&group.agent_name));
    bridge.set_agent_portrait(crate::avatar_view::portrait(app, &group.session, 36.0));
    bridge.set_host_label(group.host.as_str().into());
    bridge.set_stamp(crate::view::stamp(slide.updated_at_ms).into());
    bridge.set_slide_index(slide_idx as i32);
    bridge.set_slide_count(group.slides.len() as i32);
    bridge.set_group_index(group_idx as i32);
    bridge.set_group_count(group_count as i32);
    bridge.set_title(slide.title.as_str().into());
    bridge.set_caption(slide.summary.as_str().into());
    bridge.set_media_kind(slide.media_kind.as_str().into());
    bridge.set_artifact_label(crate::artifacts_view::card_label(&slide.artifact_type).into());
    let part_label = match (slide.part_index, slide.part_count) {
        (Some(p), Some(total)) if total > 1 => format!("Part {p}/{total}"),
        _ => String::new(),
    };
    bridge.set_part_label(part_label.into());
    bridge.set_duration_label(format_duration(slide.duration_ms).into());
    bridge.set_source_url(slide.source_url.as_deref().unwrap_or_default().into());
    bridge.set_paused(paused);

    STATE.with(|s| update_segment_bars(window, &s.borrow()));
    sync_slide_media(app, window, &slide);
}

fn update_segment_bars(window: &AppWindow, state: &ViewerState) {
    let Some(nav) = state.navigator.as_ref() else { return };
    let Some(group) = nav.active_group() else { return };
    let active_idx = nav.slide_index();
    let progress = state.progress.clamp(0.0, 1.0) as f32;
    let bars: Vec<StorySegmentBar> = (0..group.slides.len())
        .map(|idx| {
            let fill = if idx < active_idx {
                1.0
            } else if idx > active_idx {
                0.0
            } else {
                progress
            };
            StorySegmentBar { fill }
        })
        .collect();
    let bridge = window.global::<StoryViewerBridge>();
    bridge.set_segments(ModelRc::new(VecModel::from(bars)));
}

fn sync_slide_media(app: &App, window: &AppWindow, slide: &StorySlide) {
    let bridge = window.global::<StoryViewerBridge>();
    let Some(path) = slide.image_path.as_deref() else {
        bridge.set_media_loaded(false);
        bridge.set_media_loading(false);
        bridge.set_media_error("".into());
        bridge.set_media_image(slint::Image::default());
        return;
    };
    let key = media_cache_key(&slide.session, path);
    let cached = STATE.with(|s| {
        let mut st = s.borrow_mut();
        match st.cache.get(&key) {
            Some(Ok(media)) => Some(Ok(media.frames.first().map(|(img, _)| img.clone()).unwrap_or_default())),
            Some(Err(err)) => Some(Err(err.clone())),
            None => None,
        }
    });
    match cached {
        Some(Ok(img)) if img.size().width > 0 => {
            bridge.set_media_image(img);
            bridge.set_media_loaded(true);
            bridge.set_media_loading(false);
            bridge.set_media_error("".into());
            return;
        }
        Some(Err(err)) => {
            bridge.set_media_image(slint::Image::default());
            bridge.set_media_loaded(false);
            bridge.set_media_loading(false);
            bridge.set_media_error(err.into());
            return;
        }
        _ => {}
    }

    bridge.set_media_image(slint::Image::default());
    bridge.set_media_loaded(false);
    bridge.set_media_error("".into());
    let Some(rel) = host_relative_path(path) else {
        bridge.set_media_loading(false);
        return;
    };
    bridge.set_media_loading(true);

    let fetch_key = format!("image:{}:{}", slide.session, slide.artifact_id);
    let should_request = STATE.with(|s| {
        let mut st = s.borrow_mut();
        if st.fetching.contains_key(&fetch_key) || st.decoding.contains(&key) {
            return false;
        }
        st.fetching.insert(
            fetch_key,
            PendingFetch {
                session: slide.session.clone(),
                artifact_id: slide.artifact_id.clone(),
                purpose: "story-media",
                file_name: slide.file_name.clone(),
                slide_id: slide.id.clone(),
            },
        );
        true
    });
    if should_request {
        app.engine
            .borrow_mut()
            .fetch_story_media(&slide.session, &slide.artifact_id, "story-media", rel);
    }
}

fn settle_fetches(app: &App, window: &AppWindow) {
    let keys: Vec<(String, String, String, &'static str, String, String)> = STATE.with(|s| {
        s.borrow()
            .fetching
            .iter()
            .map(|(k, req)| {
                (
                    k.clone(),
                    req.session.clone(),
                    req.artifact_id.clone(),
                    req.purpose,
                    req.file_name.clone(),
                    req.slide_id.clone(),
                )
            })
            .collect()
    });
    for (fetch_key, session, artifact_id, purpose, file_name, slide_id) in keys {
        let Some(result) = app.engine.borrow_mut().take_story_media(&session, &artifact_id, purpose) else {
            continue;
        };
        STATE.with(|s| s.borrow_mut().fetching.remove(&fetch_key));
        match (purpose, result) {
            ("story-video", Ok(bytes)) => {
                if let Err(err) = save_and_open_video(&artifact_id, &file_name, &bytes) {
                    window.global::<StoryViewerBridge>().set_media_error(err.into());
                }
            }
            ("story-video", Err(err)) => {
                window.global::<StoryViewerBridge>().set_media_error(err.into());
            }
            ("story-media", Ok(bytes)) => {
                // Find the matching slide path for cache key.
                let slide = STATE.with(|s| {
                    s.borrow()
                        .navigator
                        .as_ref()
                        .and_then(|nav| nav.groups().iter().flat_map(|g| g.slides.iter()).find(|sl| sl.id == slide_id).cloned())
                });
                let Some(slide) = slide else { continue };
                let Some(path) = slide.image_path.clone() else { continue };
                let cache_key = media_cache_key(&slide.session, &path);
                let is_gif = slide.is_animated_gif() || bytes.starts_with(b"GIF8");
                if !STATE.with(|s| s.borrow_mut().decoding.insert(cache_key.clone())) {
                    continue;
                }
                let target_slide_id = slide.id.clone();
                crate::platform::runtime::handle().spawn_blocking(move || {
                    let decoded = decode_story_media(&bytes, is_gif);
                    let _ = slint::invoke_from_event_loop(move || {
                        STATE.with(|s| {
                            let mut st = s.borrow_mut();
                            st.decoding.remove(&cache_key);
                            let entry = match decoded {
                                Ok(raw_frames) => Ok(CachedMedia {
                                    frames: raw_frames
                                        .into_iter()
                                        .map(|(buf, delay)| (slint::Image::from_rgba8(buf), delay))
                                        .collect(),
                                }),
                                Err(err) => Err(err),
                            };
                            st.cache.insert(cache_key, entry);
                        });
                        if let (Some(app), Some(window)) = (crate::app(), crate::window())
                            && *app.overlay.borrow() == OVERLAY
                            && let Some(active) = active_slide()
                            && active.id == target_slide_id
                        {
                            sync_slide_media(&app, &window, &active);
                        }
                    });
                });
            }
            ("story-media", Err(err)) => {
                if let Some(active) = active_slide()
                    && active.id == slide_id
                {
                    let bridge = window.global::<StoryViewerBridge>();
                    bridge.set_media_loading(false);
                    bridge.set_media_error(err.into());
                }
            }
            _ => {}
        }
    }
}

fn save_and_open_video(artifact_id: &str, name: &str, bytes: &[u8]) -> Result<(), String> {
    let root = clarp_core::media::cache_dir().ok_or_else(|| tr!("no cache folder"))?;
    let safe = |s: &str| {
        s.chars()
            .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') { c } else { '_' })
            .collect::<String>()
    };
    let file = std::path::Path::new(name)
        .file_name()
        .map(|n| safe(&n.to_string_lossy()))
        .filter(|n| !n.is_empty() && n != "." && n != "..")
        .unwrap_or_else(|| "story.mp4".into());
    let folder = root.join("stories").join(safe(artifact_id));
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let path = folder.join(file);
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    crate::view::open_file(&path)
}

type DecodedFrame = (slint::SharedPixelBuffer<slint::Rgba8Pixel>, Duration);

fn downscale_if_needed(img: image::DynamicImage) -> image::RgbaImage {
    let (w, h) = (img.width(), img.height());
    if w > MAX_DECODE_DIMENSION || h > MAX_DECODE_DIMENSION {
        img.resize(MAX_DECODE_DIMENSION, MAX_DECODE_DIMENSION, image::imageops::FilterType::Triangle)
            .to_rgba8()
    } else {
        img.to_rgba8()
    }
}

fn decode_story_media(bytes: &[u8], is_gif: bool) -> Result<Vec<DecodedFrame>, String> {
    if is_gif {
        use image::AnimationDecoder;
        if let Ok(decoder) = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes))
            && let Ok(frames) = decoder.into_frames().collect_frames()
            && !frames.is_empty()
        {
            // Cap animated GIF frames in RAM while keeping smooth loops.
            let mut out = Vec::with_capacity(frames.len().min(60));
            for frame in frames.into_iter().take(60) {
                let (num, den) = frame.delay().numer_denom_ms();
                let ms = if den == 0 { 100 } else { (num / den).max(30) };
                let rgba = downscale_if_needed(image::DynamicImage::ImageRgba8(frame.into_buffer()));
                let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    rgba.as_raw(),
                    rgba.width(),
                    rgba.height(),
                );
                out.push((buf, Duration::from_millis(u64::from(ms))));
            }
            if !out.is_empty() {
                return Ok(out);
            }
        }
    }
    let decoded = image::load_from_memory(bytes).map_err(|e| format!("Could not decode story image: {e}"))?;
    let rgba = downscale_if_needed(decoded);
    let buf = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
    );
    Ok(vec![(buf, Duration::from_secs(1))])
}
