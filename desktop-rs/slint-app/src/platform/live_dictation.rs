//! Live dictation coordinator on the UI/audio thread: bridges `audio_input`
//! 16 kHz mono PCM16 chunks, `clarp_net::live_transcribe::LiveTranscribeHandle`,
//! and `clarp_core::transcription::LiveSessionState`, with guaranteed zero-loss
//! fallback to `POST /transcribe` on any WebSocket failure or timeout.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clarp_core::audio::Transcriptions;
use clarp_core::transcription::{
    LiveAction, LiveFinal, LiveSessionState, LiveStart, format_live_preview,
};
use clarp_net::live_transcribe::{LiveEvent, LiveTranscribeHandle};
use url::Url;

/// How long to wait for `final` after sending `{"type":"end"}` before falling
/// back to batch `POST /transcribe` (Host post-EOF wait is up to 4.5 s).
pub const FINAL_TIMEOUT: Duration = Duration::from_secs(6);
/// Maximum characters kept in the single-line recording bar live preview.
const PREVIEW_MAX_CHARS: usize = 120;
/// Maximum chunks buffered on the mic thread before WS `ready` (~30 s).
const MAX_PIPE_CHUNKS: usize = 300;

enum PipeState {
    Buffering(Vec<Vec<u8>>),
    Streaming(LiveTranscribeHandle),
    Closed,
}

/// Lock-light pipe shared between the microphone capture thread and the live
/// WebSocket session so PCM chunks stream in strict FIFO order before `end`.
pub struct LiveAudioPipe {
    inner: Mutex<PipeState>,
}

impl LiveAudioPipe {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(PipeState::Buffering(Vec::new())),
        })
    }

    /// Called from the microphone thread for every 16 kHz mono PCM16 chunk.
    pub fn push_chunk(&self, chunk: Vec<u8>) {
        if chunk.is_empty() {
            return;
        }
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        match &mut *state {
            PipeState::Buffering(buf) => {
                if buf.len() >= MAX_PIPE_CHUNKS {
                    buf.remove(0);
                }
                buf.push(chunk);
            }
            PipeState::Streaming(handle) => handle.send_audio(chunk),
            PipeState::Closed => {}
        }
    }

    fn activate(&self, handle: LiveTranscribeHandle) {
        let Ok(mut state) = self.inner.lock() else {
            return;
        };
        if let PipeState::Buffering(buf) =
            std::mem::replace(&mut *state, PipeState::Streaming(handle.clone()))
        {
            for chunk in buf {
                handle.send_audio(chunk);
            }
        }
    }

    fn close(&self) {
        if let Ok(mut state) = self.inner.lock() {
            *state = PipeState::Closed;
        }
    }
}

struct ActiveLive {
    tag: String,
    session: String,
    state: LiveSessionState,
    handle: LiveTranscribeHandle,
    pipe: Arc<LiveAudioPipe>,
}

struct EndingLive {
    target_session: String,
    wav: Vec<u8>,
    state: LiveSessionState,
    handle: LiveTranscribeHandle,
}

pub enum FinishOutcome {
    /// Live stream accepted `end`; waiting for `final` (or timeout fallback).
    WaitingForFinal,
    /// Upload `wav` via `POST /transcribe` (either live wasn't active or fell back).
    UseBatch {
        wav: Vec<u8>,
        target_session: String,
        transcription_id: Option<String>,
    },
    /// Live session had already committed before stop (no batch upload needed).
    AlreadyDone,
}

pub enum LiveOutcome {
    None,
    Changed,
    Committed {
        result: LiveFinal,
        target_session: String,
    },
    FallbackToBatch {
        wav: Vec<u8>,
        target_session: String,
        transcription_id: String,
    },
}

#[derive(Default)]
pub struct LiveDictation {
    active: Option<ActiveLive>,
    ending: HashMap<String, EndingLive>,
}

impl LiveDictation {
    /// Starts a live transcription WebSocket session for `session` and returns
    /// the audio pipe for the microphone capture thread.
    pub fn start(
        &mut self,
        base: Url,
        token: String,
        path: String,
        session: String,
        on_event: impl Fn(String, LiveEvent) + Send + Sync + 'static,
    ) -> Arc<LiveAudioPipe> {
        self.cancel_recording();
        let tag = format!("live:{}", uuid::Uuid::new_v4());
        let transcription_id = uuid::Uuid::new_v4().to_string();
        let start = LiveStart::for_dictation(&session, &transcription_id);
        let pipe = LiveAudioPipe::new();
        let event_tag = tag.clone();
        let handle = LiveTranscribeHandle::start(
            &super::runtime::handle(),
            base,
            token,
            path,
            start,
            move |event| on_event(event_tag.clone(), event),
        );
        self.active = Some(ActiveLive {
            tag,
            session,
            state: LiveSessionState::new(transcription_id),
            handle,
            pipe: pipe.clone(),
        });
        pipe
    }

    /// Single-line live preview text for `session`'s active recording, if any.
    pub fn preview_for_session(&self, session: &str) -> String {
        let Some(active) = &self.active else {
            return String::new();
        };
        if active.session != session {
            return String::new();
        }
        format_live_preview(active.state.preview(), PREVIEW_MAX_CHARS)
    }

    /// Stops live streaming when recording stops; either sends `end` and waits
    /// for `final`, or instructs `Audio` to fall back to `POST /transcribe`.
    pub fn finish_recording(
        &mut self,
        wav: Vec<u8>,
        target_session: &str,
        transcriptions: &mut Transcriptions,
        schedule_timeout: impl FnOnce(String),
    ) -> FinishOutcome {
        let Some(mut active) = self.active.take() else {
            return FinishOutcome::UseBatch {
                wav,
                target_session: target_session.to_owned(),
                transcription_id: None,
            };
        };
        active.pipe.close();
        let actions = active.state.on_stop_recording();
        let mut send_end = false;
        let mut fallback = false;
        for action in actions {
            match action {
                LiveAction::SendEnd => send_end = true,
                LiveAction::SendCancel => active.handle.cancel(),
                LiveAction::FallbackToBatch { .. } => fallback = true,
                _ => {}
            }
        }
        if send_end {
            active.handle.send_end();
            transcriptions.start(&active.tag, target_session);
            let tag = active.tag.clone();
            self.ending.insert(
                tag.clone(),
                EndingLive {
                    target_session: target_session.to_owned(),
                    wav,
                    state: active.state,
                    handle: active.handle,
                },
            );
            schedule_timeout(tag);
            return FinishOutcome::WaitingForFinal;
        }
        if fallback {
            active.handle.cancel();
            return FinishOutcome::UseBatch {
                wav,
                target_session: target_session.to_owned(),
                transcription_id: Some(active.state.transcription_id().to_owned()),
            };
        }
        FinishOutcome::AlreadyDone
    }

    /// Processes a WebSocket frame or disconnect for `tag`.
    pub fn handle_event(
        &mut self,
        tag: &str,
        event: LiveEvent,
        transcriptions: &mut Transcriptions,
    ) -> LiveOutcome {
        if self.active.as_ref().is_some_and(|a| a.tag == tag) {
            return self.handle_active_event(event);
        }
        if self.ending.contains_key(tag) {
            return self.handle_ending_event(tag, event, transcriptions);
        }
        LiveOutcome::None
    }

    fn handle_active_event(&mut self, event: LiveEvent) -> LiveOutcome {
        let Some(active) = self.active.as_mut() else {
            return LiveOutcome::None;
        };
        let was_connecting = active.state.phase() == clarp_core::transcription::LivePhase::Connecting;
        let actions = match event {
            LiveEvent::Frame(frame) => active.state.on_server_frame(frame),
            LiveEvent::Disconnected(reason) => active.state.on_disconnect(&reason),
        };
        if was_connecting && active.state.phase() == clarp_core::transcription::LivePhase::Streaming {
            active.pipe.activate(active.handle.clone());
        }
        if active.state.phase() == clarp_core::transcription::LivePhase::Fallback {
            active.pipe.close();
            active.handle.cancel();
        }
        let mut changed = false;
        for action in actions {
            match action {
                LiveAction::PreviewChanged(_) => changed = true,
                LiveAction::Commit(result) => {
                    let target_session = active.session.clone();
                    active.pipe.close();
                    self.active = None;
                    return LiveOutcome::Committed {
                        result,
                        target_session,
                    };
                }
                _ => {}
            }
        }
        if changed {
            LiveOutcome::Changed
        } else {
            LiveOutcome::None
        }
    }

    fn handle_ending_event(
        &mut self,
        tag: &str,
        event: LiveEvent,
        transcriptions: &mut Transcriptions,
    ) -> LiveOutcome {
        let Some(ending) = self.ending.get_mut(tag) else {
            return LiveOutcome::None;
        };
        let actions = match event {
            LiveEvent::Frame(frame) => ending.state.on_server_frame(frame),
            LiveEvent::Disconnected(reason) => ending.state.on_disconnect(&reason),
        };
        for action in actions {
            match action {
                LiveAction::Commit(result) => {
                    let _ = self.ending.remove(tag);
                    let Some(target_session) = transcriptions.finish(tag) else {
                        return LiveOutcome::None;
                    };
                    return LiveOutcome::Committed {
                        result,
                        target_session,
                    };
                }
                LiveAction::FallbackToBatch { .. } => {
                    let Some(ending) = self.ending.remove(tag) else {
                        return LiveOutcome::None;
                    };
                    ending.handle.cancel();
                    let Some(target_session) = transcriptions.finish(tag) else {
                        return LiveOutcome::None;
                    };
                    return LiveOutcome::FallbackToBatch {
                        wav: ending.wav,
                        target_session,
                        transcription_id: ending.state.transcription_id().to_owned(),
                    };
                }
                _ => {}
            }
        }
        LiveOutcome::None
    }

    /// Fires when `FINAL_TIMEOUT` elapses after sending `end` without `final`.
    pub fn handle_timeout(
        &mut self,
        tag: &str,
        transcriptions: &mut Transcriptions,
    ) -> LiveOutcome {
        let Some(mut ending) = self.ending.remove(tag) else {
            return LiveOutcome::None;
        };
        let actions = ending.state.on_final_timeout();
        ending.handle.cancel();
        if actions
            .iter()
            .any(|a| matches!(a, LiveAction::FallbackToBatch { .. }))
            && let Some(target_session) = transcriptions.finish(tag)
        {
            return LiveOutcome::FallbackToBatch {
                wav: ending.wav,
                target_session,
                transcription_id: ending.state.transcription_id().to_owned(),
            };
        }
        LiveOutcome::None
    }

    /// Cancels the currently recording live stream, if any.
    pub fn cancel_recording(&mut self) {
        if let Some(mut active) = self.active.take() {
            active.pipe.close();
            let _ = active.state.on_cancel();
            active.handle.cancel();
        }
    }

    /// Cancels any post-stop live transcriptions awaiting `final` for `session`.
    pub fn cancel_session(&mut self, session: &str) {
        let tags: Vec<String> = self
            .ending
            .iter()
            .filter(|(_, e)| e.target_session == session)
            .map(|(tag, _)| tag.clone())
            .collect();
        for tag in tags {
            if let Some(mut ending) = self.ending.remove(&tag) {
                let _ = ending.state.on_cancel();
                ending.handle.cancel();
            }
        }
    }

    /// Cancels everything (Host switch or window shutdown).
    pub fn cancel_all(&mut self) {
        self.cancel_recording();
        for (_, mut ending) in self.ending.drain() {
            let _ = ending.state.on_cancel();
            ending.handle.cancel();
        }
    }
}
