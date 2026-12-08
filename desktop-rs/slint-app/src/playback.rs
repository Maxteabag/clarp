//! The in-app player for published audio and video: what `MediaPlayer`
//! (ui/playback.slint) shows and what its keys and buttons do.
//!
//! Video and audio play through libmpv (`platform::mpv`), video drawn into
//! the window, from the item's own Host (a peer chat's included). Without
//! libmpv, audio from the primary Host falls back to the app's own audio
//! (`platform::audio`, which plays a chat's audio cards). One item plays at a time: opening another,
//! `close`, or a change of Host ends it. Nothing starts making sound unless
//! the caller says the user asked to play.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clarp_core::video_checkpoint::VideoCheckpointStore;
use slint::{ComponentHandle, SharedString};

use crate::platform::{self, mpv};
use crate::{AppWindow, PlaybackBridge};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Video,
    Audio,
}

/// An item to play.
#[derive(Clone)]
pub struct Request {
    /// The item's stable key (Publications: `media:<asset_id>` or
    /// `artifact:<id>`); `active_key` gives it back.
    pub key: String,
    /// The chat it was published in, as the engine knows it (a peer
    /// Host's is prefixed): its media comes from that chat's Host with that
    /// Host's token, never another's; an unread peer's item doesn't play.
    pub session: String,
    pub kind: Kind,
    /// The artifact's media on the Host (`/media/...`); only the Host's own
    /// media plays.
    pub path: String,
    pub title: String,
    pub poster: Option<slint::Image>,
    /// The length the artifact gives, until the media says its own.
    pub duration_ms: i64,
    /// Play at once (the user chose Play); otherwise open paused.
    pub autoplay: bool,
}

/// Seconds the arrow keys move; with Shift, and J/L.
const STEP: f64 = 5.0;
const LONG_STEP: f64 = 30.0;
const JUMP: f64 = 10.0;

struct Playing {
    artifact: String,
    session: String,
    kind: Kind,
    path: String,
    /// The length the artifact gave, in seconds.
    length: f64,
    video: Option<mpv::Player>,
    state: mpv::State,
    /// Last position flushed to disk for this video (seconds).
    last_persisted_pos: f64,
    /// Tells this item's late updates from a newer one's.
    generation: u64,
    /// Follows the app's audio while it plays an audio item (no libmpv).
    ticker: Option<slint::Timer>,
    /// The window was fullscreen before the player made it so.
    was_fullscreen: bool,
}

thread_local! {
    static NOW: RefCell<Option<Playing>> = const { RefCell::new(None) };
    static GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static CHECKPOINTS: RefCell<Option<VideoCheckpointStore>> = const { RefCell::new(None) };
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn with_checkpoints<R>(act: impl FnOnce(&mut VideoCheckpointStore) -> R) -> R {
    CHECKPOINTS.with(|cell| {
        let mut slot = cell.borrow_mut();
        let store = slot.get_or_insert_with(|| match VideoCheckpointStore::default_path() {
            Some(path) => VideoCheckpointStore::load_or_create(path),
            None => VideoCheckpointStore::in_memory(),
        });
        act(store)
    })
}

/// Persisted resume position (seconds) for a video key, if any.
pub fn saved_position(key: &str) -> Option<f64> {
    with_checkpoints(|store| store.resume_position(key))
}

/// Wires the bridge's buttons and keys (once, with the window).
pub fn install(window: &AppWindow) {
    let bridge = window.global::<PlaybackBridge>();
    bridge.on_toggle(toggle);
    bridge.on_seek_to(|seconds| seek_to(f64::from(seconds)));
    bridge.on_seek_by(|seconds| seek_by(f64::from(seconds)));
    bridge.on_toggle_mute(toggle_mute);
    bridge.on_set_volume(|volume| set_volume(f64::from(volume)));
    bridge.on_toggle_fullscreen(toggle_fullscreen);
    bridge.on_silence_audio_queue(|| {
        platform::audio::with(platform::audio::Audio::silence);
    });
    bridge.on_surface_resized(|w, h| {
        NOW.with(|now| {
            if let Some(video) = now.borrow().as_ref().and_then(|p| p.video.as_ref()) {
                video.resize(w.max(0) as u32, h.max(0) as u32);
            }
        });
    });
    bridge.on_key(|key, shift| key_pressed(&key, shift));
}

/// Whether an item is open in the player.
pub fn active() -> bool {
    NOW.with(|now| now.borrow().is_some())
}

/// The key of the item open in the player.
pub fn active_key() -> Option<String> {
    NOW.with(|now| now.borrow().as_ref().map(|p| p.artifact.clone()))
}

thread_local! {
    /// Pooled HTTP/2 + TLS client reused across video/audio opens on the same
    /// Host + token so opening or replaying media skips cold handshakes.
    static MEDIA_CLIENT: RefCell<Option<(String, String, clarp_net::ApiClient)>> = const { RefCell::new(None) };
}

fn pooled_media_client(base: String, token: &str, make: impl FnOnce() -> clarp_net::ApiClient) -> clarp_net::ApiClient {
    MEDIA_CLIENT.with(|slot| {
        let mut cached = slot.borrow_mut();
        if let Some((cached_base, cached_token, client)) = cached.as_ref()
            && *cached_base == base
            && cached_token == token
        {
            return client.clone();
        }
        let client = make();
        *cached = Some((base, token.to_owned(), client.clone()));
        client
    })
}

/// Opens `request` in the player, ending whatever played before.
pub fn open(app: &crate::App, request: Request) {
    close();
    let Some(window) = crate::window() else { return };
    let generation = GENERATION.with(|g| {
        g.set(g.get() + 1);
        g.get()
    });
    let bridge = window.global::<PlaybackBridge>();
    bridge.set_kind(match request.kind {
        Kind::Video => "video",
        Kind::Audio => "audio",
    }.into());
    bridge.set_title(request.title.as_str().into());
    bridge.set_has_poster(request.poster.is_some());
    bridge.set_poster(request.poster.clone().unwrap_or_default());
    bridge.set_frame(slint::Image::default());
    bridge.set_has_frame(false);
    bridge.set_playing(false);
    let resume_at = if request.kind == Kind::Video { saved_position(&request.key) } else { None };
    bridge.set_position(resume_at.unwrap_or(0.0) as f32);
    let length = request.duration_ms.max(0) as f64 / 1000.0;
    bridge.set_duration(length as f32);
    bridge.set_message(SharedString::new());
    bridge.set_has_volume(false);
    bridge.set_fullscreen(false);
    // Only the Host's own media plays.
    let path = request.path.trim().to_owned();
    let on_host = path.starts_with('/') && !path.starts_with("//");
    let mut playing = Playing {
        artifact: request.key.clone(),
        session: request.session.clone(),
        kind: request.kind,
        path: path.clone(),
        length,
        video: None,
        state: mpv::State { paused: true, volume: 100.0, position: resume_at.unwrap_or(0.0), ..mpv::State::default() },
        last_persisted_pos: resume_at.unwrap_or(0.0),
        generation,
        ticker: None,
        was_fullscreen: window.window().is_fullscreen(),
    };
    let endpoint = app.engine.borrow().endpoint_for(&request.session);
    let primary = endpoint.is_some() && endpoint == app.engine.borrow().endpoint();
    let missing = mpv::unavailable();
    match (request.kind, missing) {
        _ if !on_host => bridge.set_message(
            if request.kind == Kind::Video {
                // i18n: video card, note: the video is not on this computer
                clarp_core::tr!("Video unavailable")
            } else {
                // i18n: audio card, note: the audio is not on this computer
                clarp_core::tr!("Audio unavailable")
            }
            .into(),
        ),
        (Kind::Audio, Some(_)) if primary => {
            if request.autoplay {
                let id = request.key.clone();
                platform::audio::with(|audio| audio.toggle_media(&id, &path));
            }
            let ticker = slint::Timer::default();
            ticker.start(slint::TimerMode::Repeated, Duration::from_millis(200), follow_audio);
            playing.ticker = Some(ticker);
        }
        (_, Some(why)) => bridge.set_message(why.into()),
        (_, None) => {
            if let Some((base, token)) = endpoint {
                let base_str = base.as_str().to_owned();
                let api = pooled_media_client(base_str.clone(), &token, || {
                    let client = clarp_net::ApiClient::new(platform::runtime::handle(), |_| {});
                    client.set_endpoint(base, &token);
                    client
                });
                if request.autoplay {
                    quiet_other_sound();
                }
                bridge.set_preparing(true);
                match mpv::Player::open(api, platform::runtime::handle(), &base_str, &path, request.autoplay, resume_at, deliverer(generation)) {
                    Ok(player) => {
                        playing.video = Some(player);
                        bridge.set_has_volume(true);
                    }
                    Err(error) => {
                        eprintln!("clarp-slint video: {error}");
                        bridge.set_preparing(false);
                        bridge.set_message(error.into());
                    }
                }
            } else {
                // i18n: media player note: the Host that holds this media is not connected
                bridge.set_message(clarp_core::tr!("Not connected to its Host").into());
            }
        }
    }
    let rodio = playing.ticker.is_some();
    NOW.with(|now| *now.borrow_mut() = Some(playing));
    refresh_overlays(app);
    if rodio {
        follow_audio();
    }
}

/// Ends the open item: its sound stops at once, the player is torn down,
/// and a fullscreen it made is left.
pub fn close() {
    let Some(playing) = NOW.with(|now| now.borrow_mut().take()) else { return };
    if playing.kind == Kind::Video {
        let duration = if playing.state.duration > 0.0 { playing.state.duration } else { playing.length };
        with_checkpoints(|store| {
            let changed = if playing.state.ended {
                store.clear(&playing.artifact)
            } else {
                store.record(&playing.artifact, playing.state.position, duration, now_ms())
            };
            if changed {
                store.persist();
            }
        });
    }
    if playing.ticker.is_some() {
        platform::audio::with(|audio| audio.stop_media(&playing.artifact));
    }
    drop(playing.video);
    if let Some(window) = crate::window() {
        let bridge = window.global::<PlaybackBridge>();
        if bridge.get_fullscreen() && !playing.was_fullscreen {
            window.window().set_fullscreen(false);
        }
        bridge.set_fullscreen(false);
        bridge.set_kind(SharedString::new());
        bridge.set_frame(slint::Image::default());
        bridge.set_has_frame(false);
        bridge.set_playing(false);
        bridge.set_preparing(false);
        bridge.set_message(SharedString::new());
        clear_overlay_bridge(&bridge);
    }
    crate::motion::sync_now();
}

/// A key in the player. Escape is taken only to leave fullscreen; otherwise
/// it is left to the viewer, which closes (and calls `close`).
pub fn key_pressed(key: &str, shift: bool) -> bool {
    use slint::platform::Key;
    if !active() {
        return false;
    }
    let is = |k: Key| key == SharedString::from(k).as_str();
    let (video, sound) = NOW.with(|now| now.borrow().as_ref().map_or((false, false), |p| (p.kind == Kind::Video, p.video.is_some())));
    if is(Key::Escape) {
        let full = crate::window().is_some_and(|w| w.global::<PlaybackBridge>().get_fullscreen());
        if full {
            toggle_fullscreen();
        }
        return full;
    }
    match key {
        " " | "k" | "K" => toggle(),
        "j" | "J" => seek_by(-JUMP),
        "l" | "L" => seek_by(JUMP),
        "m" | "M" if sound => toggle_mute(),
        "f" | "F" if video => toggle_fullscreen(),
        _ if is(Key::LeftArrow) => seek_by(if shift { -LONG_STEP } else { -STEP }),
        _ if is(Key::RightArrow) => seek_by(if shift { LONG_STEP } else { STEP }),
        _ if is(Key::Home) => seek_to(0.0),
        _ if is(Key::End) => seek_to(f64::MAX),
        _ if is(Key::UpArrow) && sound => nudge_volume(5.0),
        _ if is(Key::DownArrow) && sound => nudge_volume(-5.0),
        _ => return false,
    }
    true
}

/// Play or pause.
pub fn toggle() {
    let Some((rodio, artifact, path)) = NOW.with(|now| now.borrow().as_ref().map(|p| (p.ticker.is_some(), p.artifact.clone(), p.path.clone()))) else { return };
    match rodio {
        false => {
            let resume = NOW.with(|now| {
                let now = now.borrow();
                let Some(playing) = now.as_ref() else { return None };
                let video = playing.video.as_ref()?;
                let resume = playing.state.paused || playing.state.ended;
                if resume && playing.state.ended {
                    video.seek_to(0.0);
                }
                video.set_paused(!resume);
                Some(resume)
            });
            if resume == Some(true) {
                quiet_other_sound();
            }
        }
        true => {
            platform::audio::with(|audio| audio.toggle_media(&artifact, &path));
            follow_audio();
        }
    }
}

/// Moves to `seconds` from the start (the end for anything past it).
pub fn seek_to(seconds: f64) {
    NOW.with(|now| {
        let mut now = now.borrow_mut();
        let Some(playing) = now.as_mut() else { return };
        let length = if playing.state.duration > 0.0 { playing.state.duration } else { playing.length };
        let to = if length > 0.0 { seconds.clamp(0.0, length) } else { seconds.max(0.0) };
        if playing.kind == Kind::Video {
            playing.state.position = to;
            playing.last_persisted_pos = to;
            with_checkpoints(|store| {
                if store.record(&playing.artifact, to, length, now_ms()) {
                    store.persist();
                }
            });
        }
        match &playing.video {
            Some(video) => video.seek_to(to),
            None if playing.ticker.is_none() => {}
            None => {
                let at = audio_position(&playing.artifact).unwrap_or(0.0);
                let delta = (to - at).round() as i64;
                let length = (length > 0.0).then(|| Duration::from_secs_f64(length));
                platform::audio::with(|audio| audio.seek_media(&playing.artifact, delta, length));
            }
        }
    });
    follow_audio();
}

/// Moves `seconds` forward (back when negative).
pub fn seek_by(seconds: f64) {
    let at = NOW.with(|now| {
        now.borrow().as_ref().map(|p| if p.ticker.is_some() { audio_position(&p.artifact).unwrap_or(0.0) } else { p.state.position })
    });
    if let Some(at) = at {
        seek_to(at + seconds);
    }
}

pub fn toggle_mute() {
    NOW.with(|now| {
        let now = now.borrow();
        if let Some(playing) = now.as_ref()
            && let Some(video) = &playing.video
        {
            video.set_muted(!playing.state.muted);
        }
    });
}

pub fn set_volume(volume: f64) {
    NOW.with(|now| {
        let now = now.borrow();
        if let Some(video) = now.as_ref().and_then(|p| p.video.as_ref()) {
            video.set_volume(volume);
            video.set_muted(false);
        }
    });
}

fn nudge_volume(delta: f64) {
    let volume = NOW.with(|now| now.borrow().as_ref().map(|p| p.state.volume));
    if let Some(volume) = volume {
        set_volume((volume + delta).clamp(0.0, 100.0));
    }
}

/// The picture fills the whole window, or goes back into the viewer.
pub fn toggle_fullscreen() {
    let Some(window) = crate::window() else { return };
    let Some(was) = NOW.with(|now| now.borrow().as_ref().filter(|p| p.kind == Kind::Video).map(|p| p.was_fullscreen)) else { return };
    let bridge = window.global::<PlaybackBridge>();
    let full = !bridge.get_fullscreen();
    bridge.set_fullscreen(full);
    if full || !was {
        window.window().set_fullscreen(full);
    }
}

/// A video about to sound: speech and a chat's audio clip stop.
fn quiet_other_sound() {
    platform::audio::with(|audio| {
        audio.quiet();
        if let Some(artifact) = audio.media().map(|m| m.artifact.clone()) {
            audio.stop_media(&artifact);
        }
    });
}

/// Where the audio item is, when it is the one the audio plays.
fn audio_position(artifact: &str) -> Option<f64> {
    platform::audio::with(|audio| audio.media().filter(|m| m.artifact == artifact).map(|m| m.position().as_secs_f64())).flatten()
}

/// The audio item's state into the bridge.
fn follow_audio() {
    let Some(window) = crate::window() else { return };
    let Some((artifact, length)) = NOW.with(|now| now.borrow().as_ref().filter(|p| p.ticker.is_some()).map(|p| (p.artifact.clone(), p.length))) else { return };
    use platform::audio::MediaState;
    let media = platform::audio::with(|audio| audio.media().filter(|m| m.artifact == artifact).map(|m| (m.state.clone(), m.position().as_secs_f64()))).flatten();
    let bridge = window.global::<PlaybackBridge>();
    let (playing, preparing, message, at) = match media {
        Some((MediaState::Playing, at)) => (true, false, String::new(), at),
        Some((MediaState::Paused, at)) => (false, false, String::new(), at),
        Some((MediaState::Preparing, _)) => (false, true, String::new(), 0.0),
        Some((MediaState::Failed(why), _)) => (false, false, why, 0.0),
        None => (false, false, String::new(), 0.0),
    };
    let at = if length > 0.0 { at.min(length) } else { at };
    bridge.set_playing(playing);
    bridge.set_preparing(preparing);
    bridge.set_message(message.into());
    bridge.set_position(at as f32);
}

/// Hands the player's updates for item `generation` to the UI thread: the
/// state as it comes, and of the pictures only the newest not yet shown.
fn deliverer(generation: u64) -> impl Fn(mpv::Update) + Send + Sync + 'static {
    let waiting: Arc<Mutex<Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>>> = Arc::default();
    move |update| match update {
        mpv::Update::State(state) => {
            let _ = slint::invoke_from_event_loop(move || take_state(generation, state));
        }
        mpv::Update::Frame(buffer) => {
            let first = waiting.lock().expect("frame slot").replace(buffer).is_none();
            if first {
                let waiting = waiting.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(buffer) = waiting.lock().expect("frame slot").take() {
                        take_frame(generation, buffer);
                    }
                });
            }
        }
    }
}

fn current(generation: u64) -> bool {
    NOW.with(|now| now.borrow().as_ref().is_some_and(|p| p.generation == generation))
}

fn take_frame(generation: u64, buffer: slint::SharedPixelBuffer<slint::Rgba8Pixel>) {
    if !current(generation) {
        return;
    }
    let Some(window) = crate::window() else { return };
    let bridge = window.global::<PlaybackBridge>();
    bridge.set_frame(slint::Image::from_rgba8(buffer));
    bridge.set_has_frame(true);
}

fn take_state(generation: u64, state: mpv::State) {
    let length = NOW.with(|now| {
        let mut now = now.borrow_mut();
        let playing = now.as_mut().filter(|p| p.generation == generation)?;
        let was_paused = playing.state.paused;
        playing.state = state.clone();
        let duration = if state.duration > 0.0 { state.duration } else { playing.length };
        if playing.kind == Kind::Video && state.loaded {
            if state.ended {
                playing.last_persisted_pos = 0.0;
                with_checkpoints(|store| {
                    if store.clear(&playing.artifact) {
                        store.persist();
                    }
                });
            } else {
                let paused_now = state.paused && !was_paused;
                let moved = (state.position - playing.last_persisted_pos).abs() >= 3.0;
                with_checkpoints(|store| {
                    let changed = store.record(&playing.artifact, state.position, duration, now_ms());
                    if changed && (paused_now || moved) {
                        store.persist();
                        playing.last_persisted_pos = state.position;
                    }
                });
            }
        }
        Some(playing.length)
    });
    let Some(length) = length else { return };
    let Some(window) = crate::window() else { return };
    let bridge = window.global::<PlaybackBridge>();
    bridge.set_playing(!state.paused && !state.ended && state.failed.is_none());
    bridge.set_preparing(state.failed.is_none() && (!state.loaded || state.buffering));
    bridge.set_position(state.position as f32);
    bridge.set_duration((if state.duration > 0.0 { state.duration } else { length }) as f32);
    bridge.set_volume(state.volume as f32);
    bridge.set_muted(state.muted);
    bridge.set_message(state.failed.unwrap_or_default().into());
}

fn clear_overlay_bridge(bridge: &PlaybackBridge<'_>) {
    bridge.set_voice_recording(false);
    bridge.set_voice_transcribing(0);
    bridge.set_voice_label(SharedString::new());
    bridge.set_audio_queue_count(0);
    bridge.set_audio_queue_playing(false);
    bridge.set_audio_queue_label(SharedString::new());
    bridge.set_work_active(false);
    bridge.set_work_label(SharedString::new());
    bridge.set_work_progress(-1.0);
}

/// Computes determinate plan progress `(done, total)` from the active turn's latest plan item.
fn plan_progress(engine: &clarp_engine::Engine, session: &str) -> Option<(usize, usize)> {
    let view = engine.live_view(session).filter(|_| engine.live_active(session))?;
    for item in view.items().into_iter().rev() {
        let Some(steps) = item
            .get("plan")
            .and_then(|p| p.get("steps"))
            .and_then(|s| s.as_array())
        else {
            continue;
        };
        if steps.is_empty() {
            continue;
        }
        let done = steps
            .iter()
            .filter_map(|s| s.as_object())
            .filter(|s| s.get("status").and_then(|v| v.as_str()) == Some("completed"))
            .count();
        return Some((done, steps.len()));
    }
    None
}

/// Updates the video player's live overlays (voice recording/transcription waves,
/// audio queue waiting to play, and the agent's working progress bar).
pub fn refresh_overlays(app: &crate::App) {
    let session = NOW.with(|now| {
        now.borrow()
            .as_ref()
            .filter(|p| p.kind == Kind::Video)
            .map(|p| p.session.clone())
    });
    let Some(video_session) = session else { return };
    let Some(window) = crate::window() else { return };
    let bridge = window.global::<PlaybackBridge>();

    // 1. Voice recording & transcription waves.
    let (recording, transcribing, queue_count, audio_playing, audio_paused) = platform::audio::with(|audio| {
        (
            audio.recording(),
            audio.transcriptions_in_flight(),
            audio.queued_clips() as i32,
            audio.playing(),
            audio.paused(),
        )
    })
    .unwrap_or((false, 0, 0, false, false));

    let voice_label = if recording {
        // i18n: video overlay, badge while voice dictation is recording
        clarp_core::tr!("Listening…")
    } else if transcribing == 1 {
        // i18n: video overlay, badge while one voice recording is being transcribed
        clarp_core::tr!("Transcribing…")
    } else if transcribing > 1 {
        // i18n: video overlay, badge while several voice recordings are being transcribed; {} is how many
        clarp_core::tr!("{} transcribing…", transcribing)
    } else {
        String::new()
    };

    // 2. Audio queue (clips waiting to play / currently playing).
    let audio_active = audio_playing || audio_paused;
    let audio_queue_label = match (audio_playing, audio_paused, queue_count) {
        (true, _, 0) => {
            // i18n: video overlay, badge when an agent voice clip is playing
            clarp_core::tr!("Voice playing")
        }
        (true, _, 1) => {
            // i18n: video overlay, badge when an agent voice clip is playing and 1 clip waits
            clarp_core::tr!("Voice playing · 1 waiting")
        }
        (true, _, n) => {
            // i18n: video overlay, badge when an agent voice clip is playing and several clips wait; {} is how many
            clarp_core::tr!("Voice playing · {} waiting", n)
        }
        (false, true, 0) => {
            // i18n: video overlay, badge when an agent voice clip is paused
            clarp_core::tr!("Voice paused")
        }
        (false, true, n) => {
            // i18n: video overlay, badge when an agent voice clip is paused and clips wait; {} is how many
            clarp_core::tr!("Voice paused · {} waiting", n)
        }
        (false, false, 1) => {
            // i18n: video overlay, badge when 1 agent voice clip is queued to play
            clarp_core::tr!("1 audio clip waiting")
        }
        (false, false, n) if n > 1 => {
            // i18n: video overlay, badge when several agent voice clips are queued to play; {} is how many
            clarp_core::tr!("{} audio clips waiting", n)
        }
        _ => String::new(),
    };

    // 3. Agent's working progress bar.
    let (work_active, work_label, work_progress) = {
        let engine = app.engine.borrow();
        let target = if !video_session.is_empty() {
            video_session.as_str()
        } else {
            engine.selected_session()
        };
        if target.is_empty() {
            (false, String::new(), -1.0f32)
        } else {
            let agent = engine.roster().find(target);
            let busy = agent.is_some_and(|a| a.busy);
            let (live_text, live_busy, _) = crate::live_view::status(&engine, target);
            let active = busy || live_busy;
            if !active {
                (false, String::new(), -1.0f32)
            } else {
                let name = agent
                    .map(|a| a.display_name.as_str())
                    .filter(|n| !n.is_empty())
                    .unwrap_or(target);
                let plan = plan_progress(&engine, target);
                let base_text = if !live_text.is_empty() {
                    live_text
                } else {
                    // i18n: video overlay, fallback working status for an agent
                    clarp_core::tr!("Working…")
                };
                let label = match plan {
                    Some((done, total)) if total > 0 => {
                        // i18n: video overlay, working progress with step count; {0} agent name, {1} status, {2} done, {3} total
                        clarp_core::tr!("{0}: {1} · {2}/{3}", name, base_text, done, total)
                    }
                    _ => format!("{name}: {base_text}"),
                };
                let progress = match plan {
                    Some((done, total)) if total > 0 => (done as f32 / total as f32).clamp(0.0, 1.0),
                    _ => -1.0,
                };
                (true, label, progress)
            }
        }
    };

    let prev_anim = bridge.get_voice_recording()
        || bridge.get_voice_transcribing() > 0
        || bridge.get_work_active();
    let next_anim = recording || transcribing > 0 || work_active;

    bridge.set_voice_recording(recording);
    bridge.set_voice_transcribing(transcribing);
    bridge.set_voice_label(voice_label.into());
    bridge.set_audio_queue_count(queue_count);
    bridge.set_audio_queue_playing(audio_active);
    bridge.set_audio_queue_label(audio_queue_label.into());
    bridge.set_work_active(work_active);
    bridge.set_work_label(work_label.into());
    bridge.set_work_progress(work_progress);

    if prev_anim != next_anim {
        crate::motion::sync_now();
    }
}
