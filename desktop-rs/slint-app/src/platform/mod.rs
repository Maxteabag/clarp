//! What the window offers the desktop, apart from drawing: voice replies
//! and dictation, the media-player controls (MPRIS), the tray and
//! notifications, presence, one process per desktop, and diagnostics.
//! `audio_output`, `audio_input`, `audio_coordinator` and `mpris` were
//! ported from the retired Qt Rust app, unchanged but for the runtime.

pub mod audio;
pub mod audio_coordinator;
pub mod audio_input;
pub mod audio_output;
pub mod clipboard;
pub mod desktop;
pub mod diagnostics;
pub mod keyboard;
mod live_dictation;
pub mod stall_monitor;
#[cfg(target_os = "linux")]
pub mod mpris;
pub mod mpv;
pub mod opener;
pub mod runtime;
#[cfg(windows)]
pub mod windows_capture;

/// The desktop's opener for files and URLs.
#[cfg(unix)]
pub const OPENER: &str = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };

#[cfg(target_os = "linux")]
use std::cell::RefCell;

#[cfg(target_os = "linux")]
thread_local! {
    /// The media player on the session bus, once it is served.
    static MPRIS: RefCell<Option<mpris::Mpris>> = const { RefCell::new(None) };
}

/// Serves the MPRIS player: media keys and the panel's controls pause,
/// resume and stop speech; Raise shows the window; Quit closes it.
#[cfg(target_os = "linux")]
pub fn serve_mpris() {
    let status = audio::with(|audio| audio.playback_state()).unwrap_or_default();
    runtime::handle().spawn(async move {
        let served = mpris::Mpris::serve(status, |request| {
            if let Err(error) = slint::invoke_from_event_loop(move || mpris_request(request)) {
                eprintln!("clarp-slint: dropped an MPRIS request: {error}");
            }
        })
        .await;
        match served {
            Ok(player) => {
                if let Err(error) = slint::invoke_from_event_loop(move || MPRIS.with(|slot| *slot.borrow_mut() = Some(player))) {
                    eprintln!("clarp-slint: MPRIS started after the window closed: {error}");
                }
            }
            Err(error) => eprintln!("clarp-slint: MPRIS is not available: {error}"),
        }
    });
}

#[cfg(target_os = "linux")]
fn mpris_request(request: mpris::Request) {
    use slint::ComponentHandle;
    match request {
        mpris::Request::Raise => {
            if let Some(window) = crate::window()
                && let Err(error) = window.show()
            {
                eprintln!("clarp-slint: cannot raise the window: {error}");
            }
        }
        mpris::Request::Quit => {
            if let Err(error) = slint::quit_event_loop() {
                eprintln!("clarp-slint: {error}");
            }
        }
        mpris::Request::Playback(action) => {
            audio::with(|audio| audio.playback_command(action));
        }
    }
}

/// Tells the panel what speech is doing now.
#[cfg(not(target_os = "linux"))]
pub fn publish_playback() {}

#[cfg(not(target_os = "linux"))]
pub fn serve_mpris() {}

#[cfg(target_os = "linux")]
pub fn publish_playback() {
    let Some(status) = audio::with(|audio| audio.playback_state()) else { return };
    MPRIS.with(|slot| {
        if let Some(player) = slot.borrow().as_ref() {
            player.publish(status);
        }
    });
}
