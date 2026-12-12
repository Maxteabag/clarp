//! Server-Sent Events (SSE) stream signal and event dispatching.

use clarp_core::conversation::Conversation;
use clarp_core::json::{self, Object};
use clarp_core::protocol::display_name;
use clarp_core::roster::Roster;
use clarp_net::SseSignal;
use serde_json::Value;

use crate::{Change, Engine, SPEECH_HEARD};

impl Engine {

    pub(crate) fn handle_sse(&mut self, signal: SseSignal) {
        if let SseSignal::Event(event) = &signal {
            let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
            if !self.features.is_sse_event_allowed(kind) {
                return;
            }
        }
        self.panels_sse(&signal);
        match signal {
            SseSignal::Connected(connected) => {
                if self.connected != connected {
                    self.connected = connected;
                    self.changes.push(Change::Connection);
                }
                if connected {
                    // Live at once, or after a catch-up round (`outage.rs`).
                    self.outage_stream_connected();
                } else if self.sse.running() {
                    // Dropped: the stream tries again by itself. The list,
                    // the open chat and any host-updating line stay as they
                    // are for the grace (`outage.rs`); the next snapshot
                    // ends a host-updating line.
                    self.live_stream_dropped();
                    self.viewport_dropped();
                    self.mutate_roster(Roster::stream_dropped);
                    self.outage_stream_dropped();
                } else {
                    // A deliberate stop: the caller already set the state.
                    self.live_stream_dropped();
                    self.viewport_dropped();
                    self.mutate_roster(Roster::mark_transport_unavailable);
                    let sessions: Vec<String> = self.conversations.keys().cloned().collect();
                    for session in sessions {
                        self.with_conversation(&session, Conversation::clear_running_activity);
                    }
                }
            }
            SseSignal::Error(message) => {
                // On the way to the Host: quiet for the grace, then the
                // calm out-of-reach treatment; never the raw words.
                eprintln!("Engine: event stream: {message}");
                self.outage_failed(&message);
            }
            SseSignal::Rejected { status, message } => {
                // The Host itself refused (a token it no longer knows): stop
                // spinning on 401/403 until re-authentication.
                if matches!(status, 401 | 403) {
                    self.sse.stop();
                }
                self.set_error(&message);
                self.error_is_transport = true;
            }
            SseSignal::Event(event) => self.handle_event(&event),
            SseSignal::Resubscribed => self.live_resubscribed(),
        }
    }

    pub(crate) fn handle_event(&mut self, event: &Object) {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        let session = event.get("session").and_then(Value::as_str).unwrap_or("");
        self.lifecycle_event(kind, session);
        self.send_while_working_event(kind, session, event);
        match kind {
            "audio" => {
                // A clip for the chat means its voice works again: a later
                // failure may say so once more. Speech is now set up here.
                if !self.settings.boolean(SPEECH_HEARD, false) {
                    self.settings.set(SPEECH_HEARD, true);
                }
                if !session.is_empty() {
                    self.voice_errors_shown.remove(session);
                    self.ensure_conversation(session);
                    self.with_conversation(session, |c| c.set_voice_error(""));
                }
                self.changes.push(Change::Clips(vec![event.clone()]));
            }
            "tts-error" => {
                // Speech that is muted here, or never worked on this desktop
                // (a Host without a voice), is not an error the user asked
                // to hear about; and a chat says it once, not every reply.
                if self.muted || !self.settings.boolean(SPEECH_HEARD, false) || (!session.is_empty() && !self.voice_errors_shown.insert(session.to_owned())) {
                    return;
                }
                let message = event.get("message").and_then(Value::as_str).map_or_else(|| json::string(event, "error"), str::to_owned);
                if session.is_empty() {
                    self.set_error(&message);
                } else {
                    self.ensure_conversation(session);
                    self.with_conversation(session, |c| c.set_voice_error(&message));
                }
            }
            "agent-transit" => self.transit_event(event),
            "agent-roster" => {
                self.chat_view_roster(event);
                self.roster_event(event);
            }
            clarp_core::availability::HOST_UPDATING_EVENT => self.mutate_roster(|r| r.apply_host_updating(event)),
            "delivery-updated" => {
                // F4: a send's delivery state changed without a new revision;
                // the hint carries no state, so re-read the chat's tail.
                if self.conversations.contains_key(session) {
                    self.request_tail(session, false);
                }
            }
            "transcript-updated" => {
                if self.conversations.contains_key(session) {
                    self.request_delta(session);
                }
                self.refresh_pair_conversations_for(session);
            }
            "live" => self.live_event(event),
            "stream" => self.viewport_stream(event),
            "live-changed" => self.viewport_changed(event),
            "lane-settings-updated" => self.lanes_event(),
            "agent-state" => {
                self.mutate_roster(|r| r.apply_state_event(event));
                self.stop_state_event(session, event);
                let state = event.get("kind").and_then(Value::as_str).unwrap_or("");
                // Live items show what the agent does: no placeholder rows.
                if self.live_owns(session) {
                    return;
                }
                let persona = self.roster.find(session).map(|a| display_name(a).to_owned()).unwrap_or_else(|| session.to_owned());
                if state == "thinking" {
                    self.with_conversation(session, |c| c.show_transient_thinking(&persona));
                } else if matches!(state, "tool" | "waiting" | "interrupted" | "done" | "idle" | "stopped") {
                    self.with_conversation(session, Conversation::clear_running_activity);
                }
            }
            "agent-activity" => {
                self.mutate_roster(|r| r.apply_activity_event(event));
                self.stop_activity_event(session, event);
                let mut status = event
                    .get("activity_status")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| event.get("status").and_then(Value::as_str).unwrap_or(""));
                if status.is_empty() && clarp_core::protocol::is_busy_state(event.get("state").and_then(Value::as_str).unwrap_or("")) {
                    status = "running";
                }
                let busy = self.roster.find(session).map(|a| a.busy);
                if self.live_owns(session) {
                    // The live items and the status line replace activity rows.
                } else if status != "running" || busy.is_none_or(|b| b) {
                    self.with_conversation(session, |c| c.apply_activity_event(event));
                }
            }
            "agent-focus" => {
                self.focus_changed(session);
                self.mutate_roster(|r| r.apply_focus_event(event));
                self.chat_read_event(session, event);
            }
            clarp_core::notify_events::CHAT_READ => self.chat_read_event(session, event),
            clarp_core::notify_events::SETTINGS_CHANGED => self.notification_settings_event(event),
            "queue-updated" => self.mutate_roster(|r| r.apply_queue_event(event)),
            "chat-unread" if !self.notification_events_offered() => {}
            "user-notification" | "chat-unread" => {
                self.request_snapshot();
                self.notification_event(event);
            }
            "server-version" => {
                let version = json::string(event, "version");
                if !version.is_empty() && version != self.server_version {
                    self.server_version = version;
                    self.changes.push(Change::ServerInfo);
                    self.request_snapshot();
                }
            }
            "remote-action" if event.get("action").and_then(Value::as_str) == Some("stop-agent") => self.stop(),
            // Unknown types are ignored by contract (additive-only).
            _ => {}
        }
    }
}

#[cfg(test)]
mod sse_feature_filter_tests {
    use crate::*;
    use clarp_core::features::FeatureDataRequirement;
    use clarp_core::prefs;
    use serde_json::json;

    fn make_engine(preset: &str) -> Engine {
        let mut settings = Settings::in_memory();
        prefs::set_text(&mut settings, "modulespreset", preset).unwrap();
        Engine::new(
            Config {
                base_url: "http://127.0.0.1:1".into(),
                token: String::new(),
                settings,
                workspace_store: None,
                keyring: false,
                transcript_cache: None,
                form_events: None,
            },
            || {},
        )
        .expect("engine")
    }

    #[test]
    fn disabled_features_drop_sse_events_and_clear_data_requirements() {
        let mut engine = make_engine("minimal");
        assert!(!engine.has_data_requirement(FeatureDataRequirement::ArtifactsFeed));
        assert!(!engine.has_data_requirement(FeatureDataRequirement::VoicePlayback));
        assert!(!engine.has_data_requirement(FeatureDataRequirement::TranscriptionCapabilities));
        assert!(!engine.is_sse_event_allowed("audio"));
        assert!(!engine.is_sse_event_allowed("tts-error"));
        assert!(!engine.is_sse_event_allowed("notification-settings-changed"));
        assert!(!engine.is_sse_event_allowed("attention-updated"));
        assert!(!engine.is_sse_event_allowed("artifact-updated"));
        assert!(!engine.is_sse_event_allowed("story-updated"));
        assert!(!engine.is_sse_event_allowed("intention-updated"));
        assert!(!engine.is_sse_event_allowed("dashboard-updated"));
        assert!(engine.is_sse_event_allowed("background-job-updated"));
        assert!(engine.is_sse_event_allowed("agent-state"));
        assert!(engine.is_sse_event_allowed("future-additive-event"));

        // Inject Voice audio + tts-error SSE events: must be dropped with zero clips/errors.
        let audio = json!({"type": "audio", "session": "rachel", "url": "/clips/1.mp3"})
            .as_object()
            .unwrap()
            .clone();
        engine.handle_sse(SseSignal::Event(audio));
        assert!(
            !engine.changes.iter().any(|c| matches!(c, Change::Clips(_))),
            "disabled Voice must drop audio SSE events"
        );
        assert!(
            !engine.settings().boolean(SPEECH_HEARD, false),
            "dropped audio event must not mark SPEECH_HEARD"
        );

        // Enable notification_events while in full preset, then disable via minimal preset:
        // incoming notification-settings-changed SSE events must be dropped at the engine gate.
        let mut notify_engine = make_engine("full");
        let server_info = json!({
            "capabilities": { "features": [clarp_core::notify_events::FEATURE] }
        })
        .as_object()
        .unwrap()
        .clone();
        notify_engine.notifications_server_info(&server_info);
        notify_engine.changes.clear();
        prefs::set_text(notify_engine.settings_mut(), "modulespreset", "minimal").unwrap();
        notify_engine.reload_preferences();
        notify_engine.changes.clear();
        let notify_settings = json!({
            "type": clarp_core::notify_events::SETTINGS_CHANGED,
            "events": [{"id": "reply", "default": true, "on": false}],
            "version": 9
        })
        .as_object()
        .unwrap()
        .clone();
        notify_engine.handle_sse(SseSignal::Event(notify_settings));
        assert!(
            !notify_engine.changes.contains(&Change::NotificationSettings),
            "disabled Notifications must drop notification-settings-changed SSE events"
        );

        // Switching preset to full + reloading preferences re-enables Voice SSE handling.
        prefs::set_text(engine.settings_mut(), "modulespreset", "full").unwrap();
        engine.reload_preferences();
        assert!(engine.has_data_requirement(FeatureDataRequirement::VoicePlayback));
        assert!(engine.is_sse_event_allowed("audio"));
        assert!(engine.active_sse_event_kinds().contains("audio"));
        let audio_again = json!({"type": "audio", "session": "rachel", "url": "/clips/2.mp3"})
            .as_object()
            .unwrap()
            .clone();
        engine.handle_sse(SseSignal::Event(audio_again));
        assert!(
            engine.changes.iter().any(|c| matches!(c, Change::Clips(_))),
            "re-enabled Voice must handle audio SSE events"
        );
    }

    fn focus_board(focus: &str, name: &str) -> clarp_core::json::Object {
        json!({"agents":[
            {"session":"a","agent_id":"a-id","persona":name,"focused":focus=="a"},
            {"session":"b","agent_id":"b-id","persona":"B","focused":focus=="b"}
        ]}).as_object().unwrap().clone()
    }

    fn focus(engine: &mut Engine, session: &str) {
        engine.handle_event(json!({"type":"agent-focus","session":session}).as_object().unwrap());
    }

    #[test]
    fn focus_order_a_late_snapshot_keeps_the_event_but_updates_other_fields() {
        let mut engine = make_engine("full");
        engine.roster.apply_snapshot(&focus_board("a", "First"));
        engine.snapshot_generation = 8;
        engine.snapshot_in_flight = true;
        focus(&mut engine, "b");
        assert!(engine.roster.find("b").unwrap().focused);
        engine.handle_reply(clarp_net::ApiReply::Json {
            tag: "snapshot:8".into(),
            object: focus_board("a", "Renamed"),
        });
        assert_eq!(engine.roster.find("a").unwrap().persona, "Renamed");
        assert!(engine.roster.find("b").unwrap().focused);
        assert!(!engine.roster.find("a").unwrap().focused);

        // A request begun after the event is authoritative again.
        engine.snapshot_generation = 9;
        engine.snapshot_in_flight = true;
        engine.handle_reply(clarp_net::ApiReply::Json {
            tag: "snapshot:9".into(),
            object: focus_board("a", "Renamed"),
        });
        assert!(engine.roster.find("a").unwrap().focused);
        assert!(!engine.roster.find("b").unwrap().focused);
    }

    #[test]
    fn focus_order_an_empty_event_and_a_different_hosts_snapshot_remain_independent() {
        let mut first = make_engine("full");
        let mut second = make_engine("full");
        for host in [&mut first, &mut second] {
            host.roster.apply_snapshot(&focus_board("a", "Same session"));
            host.snapshot_generation = 3;
            host.snapshot_in_flight = true;
        }
        focus(&mut first, "b");
        focus(&mut first, "");
        for host in [&mut first, &mut second] {
            host.handle_reply(clarp_net::ApiReply::Json {
                tag: "snapshot:3".into(), object: focus_board("b", "Same session"),
            });
        }
        assert!(!first.roster.agents().iter().any(|row| row.focused));
        assert!(second.roster.find("b").unwrap().focused);
    }

    #[test]
    fn focus_order_older_single_row_replies_cannot_move_focus_back() {
        let mut engine = make_engine("full");
        engine.roster.apply_snapshot(&focus_board("a", "First"));
        engine.roster_rows.row = true;
        engine.read_row("a");
        engine.read_row("b");
        focus(&mut engine, "b");
        for (session, focused) in [("a", true), ("b", false)] {
            let object = json!({
                "session":session, "agent_id":format!("{session}-id"),
                "persona":"Updated", "focused":focused
            }).as_object().unwrap().clone();
            engine.handle_reply(clarp_net::ApiReply::Json { tag: format!("agent-row:{session}"), object });
            assert_eq!(engine.roster.find(session).unwrap().persona, "Updated");
            assert!(engine.roster.find("b").unwrap().focused);
            assert!(!engine.roster.find("a").unwrap().focused);
        }
    }
}
