//! Engine wake/pump loop, voice & desktop notification event dispatch, and
//! window callback helper.

use std::rc::Rc;
use std::sync::atomic::Ordering;

use clarp_core::features::FeatureDataRequirement;
use clarp_engine::Change;

use crate::{
    App, AppWindow, PUMP_SCHEDULED, artifacts_view, perf, platform, playback, window,
};

use super::refresh::change_names;

impl App {
    /// Engine changes the voice follows: clips to play, the Host, mute,
    /// and a sent message silencing speech.
    pub(crate) fn voice(&self, changes: &[Change]) {
        let voice_playback = self
            .features
            .borrow()
            .has_data_requirement(FeatureDataRequirement::VoicePlayback);
        let mut sync_live = false;
        for change in changes {
            match change {
                Change::Clips(clips) if voice_playback => {
                    for clip in clips {
                        platform::audio::with(|audio| audio.enqueue_clip(clip.clone()));
                    }
                }
                Change::Silence => {
                    platform::audio::with(platform::audio::Audio::silence);
                }
                Change::Endpoint => {
                    // The open video read from the Host that was.
                    playback::close();
                    let endpoint = self.engine.borrow().endpoint();
                    platform::audio::with(|audio| match &endpoint {
                        Some((url, token)) => audio.set_endpoint(Some(url.clone()), token),
                        None => audio.set_endpoint(None, ""),
                    });
                    sync_live = true;
                }
                Change::HostStatus | Change::ServerInfo => {
                    sync_live = true;
                }
                Change::Preferences => {
                    let muted = self.engine.borrow().muted();
                    platform::audio::with(|audio| audio.set_muted(muted));
                    platform::desktop::muted_changed(muted);
                }
                Change::Notification(popup) => self.popup(popup),
                Change::NotificationRead(session, host, target) => {
                    platform::desktop::close_read(session, host, target)
                }
                _ => {}
            }
        }
        if sync_live {
            let live_path = {
                let engine = self.engine.borrow();
                engine
                    .live_transcription_active()
                    .then(|| engine.live_transcription_path().to_owned())
            };
            platform::audio::with(|audio| audio.set_live_transcription_path(live_path));
        }
    }

    /// A popup from the engine, as the reader's switches and the window
    /// allow: none while the window has the keyboard and shows that chat.
    fn popup(&self, popup: &clarp_engine::Popup) {
        let (on, sound) = {
            let engine = self.engine.borrow();
            (
                clarp_core::prefs::flag(engine.settings(), "notifyreplies"),
                clarp_core::prefs::flag(engine.settings(), "notifysound"),
            )
        };
        if !on || (popup.selected && platform::desktop::window_focused()) {
            return;
        }
        let incoming = &popup.notification;
        // The cached portrait's `file://` address, as the desktop takes it.
        let image = self.engine.borrow_mut().avatar_source(&popup.session);
        platform::desktop::notify(platform::desktop::Note {
            title: popup.title.clone(),
            name: Some(incoming.persona.clone())
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| popup.title.clone()),
            body: popup.body.clone(),
            session: popup.session.clone(),
            message_id: incoming.message_id.clone(),
            host: incoming.host.clone(),
            order: incoming.order.clone(),
            sound: incoming.sound(sound),
            image,
            decision_id: incoming.decision_id.clone(),
            response_type: incoming.response_type.clone(),
            choices: if let Some(failure) = incoming
                .failure
                .as_ref()
                .filter(|f| !f.action.is_empty() && f.action != "copy_details")
            {
                // A failed turn: its one action, in the words of its card.
                let action = clarp_core::turn_error::Action {
                    id: failure.action.clone(),
                    at_ms: failure.action_at_ms,
                    ..Default::default()
                };
                let label = action.label_in(
                    clarp_core::turn_error_text::app_language(),
                    chrono::Utc::now().timestamp_millis(),
                );
                vec![(
                    format!("{}{}", platform::desktop::FAILURE, failure.action),
                    label,
                )]
            } else if incoming.decision_id.is_empty() {
                Vec::new()
            } else {
                incoming
                    .options
                    .iter()
                    .map(|c| {
                        (
                            format!("{}{}", platform::desktop::CHOICE, c.id),
                            c.label.clone(),
                        )
                    })
                    .collect()
            },
        });
    }
}

/// What the voice asks of the window (`platform::audio::Notice`).
pub fn audio_notices(notices: Vec<platform::audio::Notice>) {
    use platform::audio::Notice;
    let Some(app) = crate::app() else { return };
    for notice in notices {
        match notice {
            Notice::Muted(muted) => {
                if app.engine.borrow().muted() != muted {
                    app.engine.borrow_mut().set_muted(muted);
                }
            }
            Notice::Error(message) => app.engine.borrow_mut().report_error(&message),
            Notice::Transcribed {
                text,
                trace,
                transcription,
                hands_free,
                target,
            } => {
                let session = {
                    let mut engine = app.engine.borrow_mut();
                    let session = clarp_core::protocol::voice_delivery_session(
                        &target,
                        engine.selected_session(),
                    )
                    .to_owned();
                    engine.send_dictation(
                        &text,
                        &trace,
                        &transcription,
                        hands_free,
                        &target,
                    );
                    session
                };
                if !text.trim().is_empty() && !session.is_empty() {
                    app.scroll_after_send_for_session(&session);
                }
            }
            Notice::Changed => {
                app.voice_state();
                artifacts_view::media_changed(&app);
                playback::refresh_overlays(&app);
                platform::publish_playback();
            }
        }
    }
    pump_now(&app);
}

/// Applies what the engine has queued; scheduled on the UI thread by wake.
pub fn pump() {
    PUMP_SCHEDULED.store(false, Ordering::Release);
    platform::diagnostics::awake();
    let Some(app) = crate::app() else { return };
    let started = std::time::Instant::now();
    let changes = app.engine.borrow_mut().pump();
    if !changes.is_empty() {
        let engine = started.elapsed();
        app.refresh(&changes);
        playback::refresh_overlays(&app);
        perf::woke(
            started,
            format!(
                "engine {:.1} ms; {}",
                perf::ms(engine),
                change_names(&changes)
            ),
        );
    }
}

/// Runs `act` with the app and its window, when both are there.
pub(crate) fn with_window(act: impl FnOnce(&Rc<App>, &AppWindow)) {
    if let (Some(app), Some(window)) = (crate::app(), window()) {
        act(&app, &window);
    }
}

/// Commands change state synchronously (an optimistic row, a selection):
/// show it without waiting for the next wake.
pub fn pump_now(app: &Rc<App>) {
    let started = std::time::Instant::now();
    let mut changes = app.engine.borrow_mut().pump();
    let sessions: Vec<String> = app
        .pane_state
        .borrow()
        .iter()
        .map(|p| p.session.clone())
        .collect();
    changes.extend(sessions.into_iter().map(Change::Conversation));
    app.refresh(&changes);
    perf::woke(started, format!("command: {}", change_names(&changes)));
}
