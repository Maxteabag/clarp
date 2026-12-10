//! Pane headers, composer projection, message/live/history splicing, and fast live updates.

use clarp_engine::Engine;
use slint::{Model, ModelRc, SharedString};

use crate::view::{Shown, attachment, sync_rows};
use crate::{App, Attachment, MessageRow, PaneView};

use super::*;

impl App {
    pub(super) fn pane_view(&self, pane: &PaneState) -> PaneView {
        let mut view = pane.view.clone();
        view.draft = pane.draft.clone().into();
        view.draft_set = pane.draft_set;
        view.focus_composer = pane.focus_composer;
        view.focus_transcript = pane.focus_transcript;
        view.to_latest = pane.to_latest;
        view.scroll_request = pane.scroll_request;
        view.scroll_amount = pane.scroll_amount;
        view.seek_request = pane.seek_request;
        view.seek_index = pane.seek_index;
        view.seek_down = pane.seek_down;
        view.stopped = pane.stopped;
        view.marked = if pane.marked.0 == pane.session { pane.marked.1.clone() } else { String::new() }.into();
        view.reveal_request = pane.reveal_request;
        view.reveal_index = pane.reveal_index;
        view.is_artifact = clarp_core::panes::is_artifact_session(&pane.session);
        view.draft_cursor = pane.draft_cursor;
        crate::mention_view::apply(self, pane, &mut view);
        view.scroll_kind = pane.scroll_kind.into();
        view
    }

    pub(super) fn header(&self, engine: &Engine, view: &mut PaneView, session: &str) {
        let agent = engine.roster().find(session);
        view.name = if session.is_empty() { SharedString::new() } else { engine.chat_name(session).into() };
        // The header's avatar without its portrait (`header_portrait`).
        view.initial = crate::view::initial(&view.name);
        view.symbol = agent.map(|a| a.avatar_symbol.clone()).unwrap_or_default().into();
        // The status line starts with the Host badge, then a moved agent's
        // "Moved to …" (#651, Host contract 125).
        view.host = engine.host_badge(session).into();
        view.moved = agent.map(clarp_core::all_hosts::moved_line).unwrap_or_default().into();
        view.moving = crate::profile_view::moving_line(engine, session).into();
        view.pair = session.starts_with("pair:");
        view.backend = agent.map(|a| a.backend.clone()).unwrap_or_default().into();
        view.model = agent.map(|a| a.model.clone()).unwrap_or_default().into();
        view.effort = agent.map(|a| a.effort.clone()).unwrap_or_default().into();
        view.status = agent.map(|a| a.status_text.clone()).unwrap_or_default().into();
        view.default_effort = agent.map(|a| engine.default_effort_for_model(&a.backend, &a.model)).unwrap_or_default().into();
        view.busy = agent.is_some_and(|a| a.busy);
        view.working = crate::cells_view::working(engine, session);
        let (status, busy, key) = crate::live_view::status(engine, session);
        if engine.live_active(session) {
            // The status line, or the working row's shimmer, stands in for
            // the typing dots.
            view.working = false;
        }
        view.live_status = status.into();
        view.live_busy = busy;
        view.live_stop_key = key.into();
        view.stall = Self::stall_indicator(engine, session).into();
        view.availability = Self::availability_line(engine, session).into();
        view.stall_stop = clarp_core::stall::STOP_LABEL.into();
        // The stalled indicator's Stop names its key, as the status line's does.
        if !view.stall.is_empty() && view.live_stop_key.is_empty() {
            view.live_stop_key = crate::live_view::stop_key(engine).into();
        }
        let path = agent.map(|a| a.working_directory.clone()).unwrap_or_default();
        if path.is_empty() {
            view.workspace_kind = SharedString::new();
            view.workspace_label = SharedString::new();
        } else {
            let described = self.workspaces.borrow_mut().describe(&path, engine.shared_filesystem());
            view.workspace_kind = clarp_core::json::string(&described, "kind").into();
            view.workspace_label = clarp_core::json::string(&described, "label").into();
        }
    }

    /// Recording, transcribing and playback, for every pane.
    pub fn voice_state(&self) {
        let (recording_session, playing) =
            crate::platform::audio::with(|audio| (audio.recording().then(|| audio.recording_target()), audio.playing() || audio.paused()))
                .unwrap_or((None, false));
        let mut panes = self.pane_state.borrow_mut();
        for index in 0..panes.len() {
            let pane = &mut panes[index];
            let session = pane.session.clone();
            let transcribing = crate::platform::audio::with(|audio| audio.transcriptions_for_session(&session)).unwrap_or(0);
            let recording = recording_session.as_deref() == Some(session.as_str());
            if pane.view.transcribing == transcribing && pane.view.recording == recording && pane.view.playing == playing {
                continue;
            }
            pane.view.transcribing = transcribing;
            pane.view.recording = recording;
            pane.view.playing = playing;
            let view = self.pane_view(pane);
            pane.view = view.clone();
            self.panes.set_row_data(index, view);
        }
    }

    pub(super) fn composer(engine: &Engine, view: &mut PaneView, session: &str) {
        let attachments: Vec<Attachment> = engine.attachments(session).iter().map(attachment).collect();
        crate::model_sync::sync_nested_model_rc(&mut view.attachments, attachments);
        view.can_send = engine.can_send(session);
        view.queued = crate::view::queued_shown(session, engine.queue_count(session));
        view.quota_notice = engine.quota_notice(session).into();
        view.queue_paused = engine.queue_paused(session);
        view.stop_notice = engine.composer_stop_notice(session).into();
        // The queue strip: the loaded queue's waiting messages, while the
        // Host still counts some (a stale list never outlives its count).
        // Hidden by the reader's setting (Show the queue off): no line at all.
        let listed = (view.queued > 0 || engine.queue_count(session) > 0) && crate::queue_strip::shown(engine);
        let waiting = if listed { crate::queue_strip::waiting(engine, session) } else { Vec::new() };
        // The line also says what the Host did with a send instead while
        // nothing waits, so it is asked whenever the line may show.
        let chip = if crate::queue_strip::shown(engine) { crate::queue_strip::chip(engine, session) } else { Default::default() };
        view.chip_kind = chip.kind.into();
        view.chip_target = chip.target.into();
        view.chip_label = chip.label.into();
        view.chip_count = chip.count;
        view.chip_reason = chip.reason.into();
        view.chip_acting = chip.acting;
        crate::model_sync::sync_nested_model_rc(&mut view.waiting, waiting);
        view.waiting_refused = if chip.count > 0 {
            clarp_core::queue_line::refusal_line(&engine.turn_queue_refusal(session)).into()
        } else {
            Default::default()
        };
        let (meter, warn) = crate::queue_strip::meter(engine, session);
        view.meter = meter.into();
        view.meter_warn = warn;
    }

    /// The open chat's working indicator for a stalled turn (#249), "" when
    /// the Host offers no Stop for a stall.
    /// In Conversation view the Running box carries it, Stop inside (#702):
    /// the pane then draws no line of its own.
    pub(super) fn stall_indicator(engine: &Engine, session: &str) -> String {
        if crate::live_view::running_box_shown(engine, session) {
            return String::new();
        }
        let Some(agent) = engine.roster().find(session) else { return String::new() };
        let Some(since) = clarp_core::stall::stop_offered(agent) else { return String::new() };
        clarp_core::stall::indicator(since, chrono::Utc::now().timestamp_millis(), agent.queued_turn_count > 0)
    }

    /// The chat header's portrait: the one the chat list draws (its size,
    /// already made), or none for an empty pane or a pair room.
    pub(super) fn header_portrait(&self, session: &str) -> slint::Image {
        if session.is_empty() || session.starts_with("pair:") {
            return slint::Image::default();
        }
        let sizes = crate::avatar_view::sizes(self);
        let compact = crate::window().is_some_and(|w| w.get_explorer_compact());
        crate::avatar_view::portrait(self, session, if compact { sizes.compact } else { sizes.row })
    }

    /// Why the open chat's agent cannot answer the user now (#918), the
    /// header's short line, counted on its Host's clock; "" while it can,
    /// and while it works on the user's own turn (`header_line`). The chat
    /// list keeps its own line (`view::row_activity`).
    pub(super) fn availability_line(engine: &Engine, session: &str) -> String {
        let clock = clarp_core::availability::Clock::now(engine.host_clock_offset_ms(session));
        let roster = engine.roster();
        let audience = roster.find(session).map(|a| a.working_audience.as_str()).unwrap_or_default();
        roster.availability(session).and_then(|a| clarp_core::availability::header_line(a, audience, clock)).unwrap_or_default()
    }

    /// Updates only each pane's Host-down panel state (from the 1 s countdown
    /// tick) without rebuilding unrelated views or touching panes whose down
    /// state did not change.
    pub fn refresh_host_down(&self) {
        let Ok(engine) = self.engine.try_borrow() else { return };
        let Ok(mut panes) = self.pane_state.try_borrow_mut() else { return };
        for index in 0..panes.len() {
            let pane = &mut panes[index];
            if !pane.view.shown {
                pane.dirty_chrome = true;
                continue;
            }
            let mut next = pane.view.clone();
            crate::host_down_view::pane(&engine, &mut next, &pane.session);
            if next.down_shown == pane.view.down_shown
                && next.read_only_host == pane.view.read_only_host
                && next.can_send == pane.view.can_send
                && next.down == pane.view.down
            {
                continue;
            }
            pane.view.down_shown = next.down_shown;
            pane.view.read_only_host = next.read_only_host;
            pane.view.can_send = next.can_send;
            pane.view.down = next.down;
            if let Some(mut row) = self.panes.row_data(index).filter(|row| row.id == pane.view.id) {
                row.down_shown = pane.view.down_shown;
                row.read_only_host = pane.view.read_only_host.clone();
                row.can_send = pane.view.can_send;
                row.down = pane.view.down.clone();
                self.panes.set_row_data(index, row);
            }
        }
    }

    /// Once a second with the turn clock: a stalled chat's minutes move on,
    /// so only the panes whose indicator changed are rewritten.
    pub fn tick_stall_notices(&self) {
        let Ok(engine) = self.engine.try_borrow() else { return };
        let Ok(mut panes) = self.pane_state.try_borrow_mut() else { return };
        for index in 0..panes.len() {
            let pane = &mut panes[index];
            if !pane.view.shown || pane.view.stall.is_empty() {
                continue;
            }
            let stall = Self::stall_indicator(&engine, &pane.session);
            if pane.view.stall == stall.as_str() {
                continue;
            }
            pane.view.stall = stall.into();
            if let Some(mut row) = self.panes.row_data(index).filter(|row| row.id == pane.view.id) {
                row.stall = pane.view.stall.clone();
                self.panes.set_row_data(index, row);
            }
        }
    }

    /// Every ten seconds (`App::tick_availability`): the header lines of
    /// agents that cannot answer count their wait; only the panes whose
    /// line changed are rewritten.
    pub fn tick_availability_lines(&self) {
        let Ok(engine) = self.engine.try_borrow() else { return };
        let Ok(mut panes) = self.pane_state.try_borrow_mut() else { return };
        for index in 0..panes.len() {
            let pane = &mut panes[index];
            if !pane.view.shown || pane.view.availability.is_empty() {
                continue;
            }
            let line = Self::availability_line(&engine, &pane.session);
            if pane.view.availability == line.as_str() {
                continue;
            }
            pane.view.availability = line.into();
            if let Some(mut row) = self.panes.row_data(index).filter(|row| row.id == pane.view.id) {
                row.availability = pane.view.availability.clone();
                self.panes.set_row_data(index, row);
            }
        }
    }

    /// Fast O(1) tail-only streaming path for `Change::Live(session)`-only ticks:
    /// when the live turn's entry keys, durable-row takeovers, and absorbed/hidden
    /// sets are unchanged, patches only the changed live row (and its tail block)
    /// in place without re-running history folding, presentation, `RowCache`,
    /// artifact cards, or full transcript signatures. Returns `false` whenever
    /// structural changes require a full `self.messages(pane)` pass.
    pub(super) fn try_fast_live_update(&self, pane: &mut PaneState) -> bool {
        let Some(prev_shape) = pane.last_live_shape.as_ref() else {
            return false;
        };
        if pane.had_live_error || pane.shown.is_empty() {
            return false;
        }
        let (live, conversation) = {
            let engine = self.engine.borrow();
            let has_live_error = engine
                .live_view(&pane.session)
                .and_then(|v| v.turn())
                .and_then(clarp_core::turn_error::of_live_turn)
                .is_some();
            if has_live_error {
                return false;
            }
            let rows = engine.conversation(&pane.session).map_or(&[][..], |c| c.rows());
            let conversation = crate::live_view::conversation_view(&engine, &pane.session, rows);
            let expanded = self.expanded.borrow();
            let live = crate::live_view::present(&engine, &pane.session, rows, &expanded);
            (live, conversation)
        };
        let Some(live) = live else {
            return false;
        };
        let next_shape = LiveShape::of(&live, conversation);
        if &next_shape != prev_shape {
            return false;
        }
        let mut targets: Vec<(usize, &clarp_core::live_present::Entry)> = Vec::new();
        for entry in live.entries.iter().filter(|e| e.row.is_empty()) {
            // Live entries reside at the tail of `pane.shown`; scanning in reverse
            // avoids O(N) head-to-tail scans across long transcripts on every token.
            let Some(at) = pane.shown.iter().rposition(|s| s.3 == entry.key) else {
                return false;
            };
            targets.push((at, entry));
        }
        let mut updated = 0usize;
        for (at, entry) in targets {
            let Some(prev_row) = pane.messages.row_data(at) else {
                return false;
            };
            let edge = prev_row.work_box.clone();
            let signature = boxed_signature(&crate::live_view::signature(entry), &edge);
            if pane.shown[at].2 == signature {
                continue;
            }
            pane.shown[at].2 = signature;
            let prev_shimmer = !prev_row.live.shimmer.is_empty();
            let mut row = pane.rows.live_row(entry);
            let next_shimmer = !row.live.shimmer.is_empty();
            row.work_box = edge;
            let nested_changed = crate::view::reuse_message_row_models(&prev_row, &mut row);
            if prev_row != row {
                pane.messages.set_row_data(at, row);
            } else if nested_changed {
                pane.book.invalidate(row.id.as_str());
            }
            crate::view::record_in_place_update();
            updated += 1;
            if next_shimmer {
                pane.has_shimmer = true;
            } else if prev_shimmer {
                pane.has_shimmer = (0..pane.messages.row_count())
                    .any(|i| pane.messages.row_data(i).is_some_and(|r| !r.live.shimmer.is_empty()));
            }
        }
        if updated > 0 {
            let tail = pane.shown.last().map(|s| (s.3.clone(), s.2.clone()));
            if pane.tail.is_some() && tail != pane.tail && !pane.report.follows {
                pane.view.news = true;
            }
            pane.tail = tail;
            crate::scroll_journal::event(&pane.id, &format!("rows -0 +0 ~{updated}"));
            pane.book.mark_rows_changed();
            crate::scroll_book::measure_soon();
        }
        true
    }

    pub(super) fn messages(&self, pane: &mut PaneState) {
        pane.dirty_messages = false;
        crate::artifacts_view::settle_downloads(self, &pane.session);
        // Live items (§7): the open turn's rows, over the /log rows. A live
        // /log row an item shows is not shown twice, nor a durable row (or
        // its tools) the item rows show instead.
        // Finished turns fold the same way (§7.6): their rows show as the
        // fold, their tools as its rows.
        let (live, history, projection, reasons, errors) = {
            let engine = self.engine.borrow();
            let rows = engine.conversation(&pane.session).map_or(&[][..], |c| c.rows());
            // Failed turns the Host explains (`turn_error_explained`): one
            // card each, repeats as one, the live failure until its notice lands.
            let live_error = engine.live_view(&pane.session).and_then(|v| v.turn()).and_then(|turn| {
                Some((clarp_core::json::string(turn, "turn_id"), clarp_core::turn_error::of_live_turn(turn)?))
            });
            let errors = clarp_core::turn_error::plan(rows, live_error.as_ref().map(|(id, error)| (id.as_str(), error.clone())));
            // Why each turn that did not complete ended (`turn_end_reason`, #731);
            // a turn its card explains says it once, on the card.
            let mut reasons = if engine.turn_end_reason(&pane.session) { clarp_core::turn_reason::ended(rows) } else { Vec::new() };
            reasons.retain(|line| !errors.traces.contains(&line.turn_id));
            let expanded = self.expanded.borrow();
            let live = crate::live_view::present(&engine, &pane.session, rows, &expanded);
            let history = crate::live_view::history(&engine, &pane.session, rows, &expanded, live.as_ref());
            // Conversation view (#702): the rows it leaves out, and each
            // finished turn's Show work on its reply.
            let projection = crate::live_view::conversation_view(&engine, &pane.session, rows).then(|| clarp_core::chat_view::project(rows, &expanded));
            (live, history, projection, reasons, errors)
        };
        let mut hide = history.hidden_rows.clone();
        hide.extend(errors.hidden.iter().cloned());
        if let Some(projection) = &projection {
            hide.extend(projection.hidden_rows.iter().cloned());
        }
        let mut strip = history.stripped_calls.clone();
        if let Some(live) = &live {
            hide.extend(live.absorbed_rows.iter().chain(&live.hidden_rows).cloned());
            strip.extend(live.stripped_calls.iter().cloned());
        }
        let mut presented = self.engine.borrow_mut().presented_except(&pane.session, &hide, &strip);
        if let Some(live) = &live {
            presented.retain(|row| !live.hidden_rows.contains(&row.message.id));
        }
        let always = self.engine.borrow().chat_activity_mode(&pane.session) == clarp_core::presentation::ALWAYS_VISIBLE;
        let expanded = self.expanded.borrow();
        let stamps = self.prefs.borrow().timestamps;
        let (session_artifacts, has_more) = {
            let engine = self.engine.borrow();
            (
                engine.artifacts_for_session(&pane.session),
                engine.conversation(&pane.session).is_some_and(|c| c.has_more()),
            )
        };
        pane.view.artifact_count = session_artifacts.len() as i32;
        let artifacts = crate::cells_view::artifacts_by_row(&presented, &session_artifacts, has_more);
        // A native form's card reads its spec when it is drawn.
        crate::form_view::want(self, &session_artifacts);
        let agent_name = self.engine.borrow().roster().find(&pane.session).map(|a| clarp_core::protocol::display_name(a).to_owned()).unwrap_or_default();
        let has_at_mention = presented.iter().any(|r| r.message.role == "user" && r.message.text.contains('@'));
        let mentionable = if has_at_mention { crate::mention_view::candidates(&self.engine.borrow()) } else { Vec::new() };
        let cursor = self.artifact_cursor.borrow().clone();
        // Image blocks show the keyboard's place from the bridge.
        if let Some(window) = crate::window() {
            use slint::ComponentHandle;
            let bridge = window.global::<crate::ArtifactBridge>();
            if bridge.get_cursor() != cursor.as_str() {
                bridge.set_cursor(cursor.clone().into());
            }
            let tile = crate::artifacts_view::tile();
            if bridge.get_tile() != tile {
                bridge.set_tile(tile);
            }
        }
        let choices = self.artifact_choices.borrow().clone();
        let drafts = self.artifact_drafts.borrow().clone();
        let editing = self.artifact_editing.borrow().clone();
        // Decisions shown pending with a why line keep it once answered.
        for artifact in &session_artifacts {
            let is_pending = artifact.get("decision").and_then(|d| d.get("status")).and_then(serde_json::Value::as_str) == Some("pending");
            if !is_pending {
                continue;
            }
            let id = artifact.get("artifact_id").and_then(serde_json::Value::as_str).unwrap_or_default();
            if id.is_empty() || self.artifact_seen_pending.borrow().contains(id) {
                continue;
            }
            let shown = crate::artifacts_view::artifact_item(artifact);
            if shown.pending && !shown.meta.is_empty() {
                self.artifact_seen_pending.borrow_mut().insert(shown.id.to_string());
            }
        }
        let seen_pending = self.artifact_seen_pending.borrow().clone();
        let state = crate::artifacts_view::CardState { cursor: &cursor, choices: &choices, drafts: &drafts, editing: &editing, seen_pending: &seen_pending };
        let overrides = crate::commands::overrides_of(&self.engine.borrow());
        pane.presented_with = Some(self.presentation_key(&pane.session));
        let image_host = self.engine.borrow().transcript_image_host(&pane.session).map(str::to_owned);
        // The find bar's words, marked in the rows holding them all.
        let highlight = crate::find_view::highlight(&pane.id, &pane.session);
        let lit: std::collections::HashSet<String> = highlight
            .as_ref()
            .map(|h| {
                presented
                    .iter()
                    .filter(|row| crate::find_view::row_matches(&row.message, &h.terms))
                    .map(|row| row.message.id.clone())
                    .collect()
            })
            .unwrap_or_default();
        let built = pane.rows.rows(&presented, always, &expanded, &pane.session, image_host.as_deref(), highlight.as_ref().map(|h| (h, &lit)));
        let lit_key = highlight.as_ref().map(|h| format!("{}{}", h.terms.join(" "), h.open)).unwrap_or_default();
        let has_receipt = built.iter().any(|r| !r.receipt.key.is_empty());
        let artifacts_by_id: std::collections::HashMap<&str, &serde_json::Value> = if has_receipt {
            session_artifacts
                .iter()
                .filter_map(|a| a.get("artifact_id").and_then(serde_json::Value::as_str).map(|id| (id, a)))
                .collect()
        } else {
            std::collections::HashMap::new()
        };
        let now = std::time::Instant::now();
        let mut unsent = std::collections::HashMap::new();
        let mut kept = std::collections::HashMap::new();
        let rows: Vec<MessageRow> = presented
            .iter()
            .zip(&artifacts)
            .zip(built)
            .map(|((row, artifacts), mut shown)| {
                if !stamps {
                    shown.stamp = SharedString::new();
                }
                // An unsent message says so only once the grace period has
                // passed; the pane is refreshed then, once.
                if shown.pending {
                    let since = pane.unsent.get(&row.message.id).copied();
                    let first = since.unwrap_or(now);
                    unsent.insert(row.message.id.clone(), first);
                    match crate::view::send_status_due(now.duration_since(first)) {
                        Ok(()) => shown.status_due = true,
                        Err(left) if since.is_none() => {
                            let session = pane.session.clone();
                            slint::Timer::single_shot(left, move || {
                                if let Some(app) = crate::app() {
                                    app.refresh(&[Change::Conversation(session)]);
                                }
                            });
                        }
                        Err(_) => {}
                    }
                }
                // Show work on a finished turn's reply (Conversation view).
                if let Some(work) = projection.as_ref().and_then(|p| p.anchors.get(&row.message.id)) {
                    shown.work_key = work.key.clone().into();
                    shown.work_open = work.open;
                }
                // A failed turn's card: its count, buttons and Details.
                if let Some(error) = row.message.turn_error.as_ref().filter(|_| shown.author == "error" && !row.message.automated) {
                    shown.error = crate::turn_error_view::finish(error, &row.message.id, &pane.session, &errors, &self.engine.borrow());
                }
                // A message addressed to this chat's agent by an @-mention.
                if shown.author == "user" && !mentionable.is_empty() && row.message.text.contains('@') {
                    shown.meta = crate::mention_view::sent_to(&mentionable, &pane.session, &row.message.text).into();
                }
                // A receipt names whose question it was and goes to its card
                // when the card is in the chat.
                if !shown.receipt.key.is_empty() {
                    let card = artifacts_by_id.get(shown.receipt.artifact_id.as_str()).copied();
                    shown.receipt.agent = agent_name.clone().into();
                    shown.receipt.linked = card.is_some();
                    if let Some(card) = card {
                        shown.receipt.kind = if card.get("type").and_then(serde_json::Value::as_str) == Some("question") { "QUESTION" } else { "DECISION" }.into();
                    }
                }
                if artifacts.is_empty() {
                    if let Some(model) = pane.cards.remove(&row.message.id) {
                        if model.row_count() > 0 {
                            model.set_vec(Vec::new());
                        }
                        shown.artifacts = ModelRc::from(model.clone());
                        kept.insert(row.message.id.clone(), model);
                    }
                } else {
                    let engine = self.engine.borrow();
                    let cards: Vec<crate::ArtifactItem> = artifacts.iter().map(|a| crate::artifacts_view::card_with_overrides(a, &engine, &state, &overrides)).collect();
                    let model = pane.cards.remove(&row.message.id).unwrap_or_default();
                    crate::artifacts_view::update_cards(&model, cards);
                    shown.artifacts = ModelRc::from(model.clone());
                    kept.insert(row.message.id.clone(), model);
                }
                shown
            })
            .collect();
        pane.cards = kept;
        pane.unsent = unsent;
        // Opened activity the Host sent without its tool calls: fetch them.
        let mut engine = self.engine.borrow_mut();
        for (row, shown) in presented.iter().zip(&rows) {
            if !shown.expanded {
                continue;
            }
            if row.group_label.is_empty() {
                if row.message.tool_details_available {
                    engine.load_tool_details(&pane.session, &row.message.id);
                }
            } else {
                for id in &row.group_ids {
                    engine.load_tool_details(&pane.session, id);
                }
            }
        }
        for id in &history.details_wanted {
            engine.load_tool_details(&pane.session, id);
        }
        // Plain-English tools: the latest open rows' calls, explained.
        let narrating = engine.narrator_enabled() && !engine.narrator_unavailable();
        if narrating {
            for tool in &history.unexplained {
                if !engine.explanation_failed(&pane.session, tool) {
                    engine.request_explanation(&pane.session, tool);
                }
            }
        }
        let mut rows = rows;
        let recent = rows.len().saturating_sub(NARRATED_ROWS);
        for (index, (row, shown)) in presented.iter().zip(rows.iter_mut()).enumerate() {
            if !narrating || index < recent || !shown.expanded {
                continue;
            }
            let calls: Vec<crate::ToolRow> = row
                .tools
                .iter()
                .zip(shown.tools.iter())
                .map(|(tool, mut card)| {
                    let Some(activity) = tool.as_object() else { return card };
                    let failed = engine.explanation_failed(&pane.session, activity);
                    card.narrated = !failed;
                    card.explanation = engine.explanation_for(&pane.session, activity).into();
                    if !failed && card.explanation.is_empty() {
                        engine.request_explanation(&pane.session, activity);
                    }
                    card
                })
                .collect();
            crate::model_sync::sync_nested_model_rc(&mut shown.tools, calls);
        }
        drop(engine);
        // Extract structured web & file:// citations from assistant replies so
        // inline citation chips and the right-panel Sources drawer stay current.
        {
            let mut cite_entries = Vec::new();
            for row in &presented {
                if row.message.role == "assistant" {
                    let body = if row.body.is_empty() { row.message.text.as_str() } else { row.body.as_str() };
                    if body.contains("http://") || body.contains("https://") || body.contains("file://") {
                        let list = crate::artifact_panel::extract_citations(body);
                        if !list.is_empty() {
                            cite_entries.push((row.message.id.clone(), list));
                        }
                    }
                }
            }
            if crate::artifact_panel::update_pane_citations(&pane.id, cite_entries)
                && let Some(window) = crate::window()
            {
                use slint::ComponentHandle;
                let bridge = window.global::<crate::BlockBridge>();
                bridge.set_sources_rev(bridge.get_sources_rev().wrapping_add(1));
            }
        }
        let pictures_landed = crate::artifacts_view::pictures_landed();
        let signatures: Vec<String> = artifacts
            .iter()
            .zip(&rows)
            .map(|(a, row)| row_signature(a, row, image_host.as_deref(), pictures_landed, &lit, &lit_key))
            .collect();
        let mut fresh: Vec<Shown> = presented
            .into_iter()
            .zip(rows.iter().map(|r| r.expanded))
            .zip(signatures)
            .map(|((row, open), s)| {
                let key = row.message.id.clone();
                (row, open, s, key)
            })
            .collect();
        let mut rows = rows;
        let mut kept: std::collections::HashSet<String> = std::collections::HashSet::new();
        self.splice_history(pane, &history, &mut fresh, &mut rows, &mut kept);
        if let Some(live) = &live {
            self.splice_live(pane, live, &mut fresh, &mut rows);
            kept.extend(live.entries.iter().filter(|e| e.row.is_empty()).map(|e| e.key.clone()));
        }
        if let Some((key, error)) = &errors.live {
            splice_live_error(key, error, &pane.session, &errors, &self.engine.borrow(), &mut fresh, &mut rows);
        }
        splice_turn_reasons(&reasons, &mut fresh, &mut rows);
        self.splice_coordination(pane, &mut fresh, &mut rows, &mut kept);
        if let Some(projection) = &projection {
            box_work(projection, &history, live.as_ref(), &mut fresh, &mut rows);
        }
        if !always {
            self.fold_thinking_runs(pane, &mut fresh, &mut rows);
        }
        pane.rows.keep_live(&kept.iter().map(String::as_str).collect());
        pane.last_live_shape = live.as_ref().map(|l| LiveShape::of(l, projection.is_some()));
        pane.had_live_error = errors.live.is_some();
        pane.has_shimmer = rows.iter().any(|row| !row.live.shimmer.is_empty());
        pane.has_clock_artifact = rows.iter().any(|row| row.artifacts.iter().any(|a| a.kind == "countdown" || a.media_started >= 0));
        pane.has_images = rows.iter().any(|row| row.blocks.iter().any(|b| b.kind == "images"));
        let (removed, inserted, updated) = sync_rows(&pane.messages, &mut pane.shown, fresh, rows, |id| pane.book.invalidate(id));
        // The latest row changed while the reader does not follow the end
        // (scrolled up, whether or not the end shows for a frame): news.
        // Older rows read in at the top leave the latest row as it was.
        let tail = pane.shown.last().map(|s| (s.3.clone(), s.2.clone()));
        if pane.tail.is_some() && tail != pane.tail && !pane.report.follows {
            pane.view.news = true;
        }
        pane.tail = tail;
        if removed + inserted + updated > 0 {
            pane.book.mark_rows_changed();
            crate::scroll_journal::event(&pane.id, &format!("rows -{removed} +{inserted} ~{updated}"));
        }
        crate::scroll_book::measure_soon();
        self.fill_conversation(pane, projection.is_some());
    }

    /// A Conversation page shorter than the screen must not look empty:
    /// older pages are read, as scrolling up reads them, until there are
    /// enough rows, history ends or five pages were read this round. A new
    /// round begins when the chat opens or switches to Conversation.
    pub(super) fn fill_conversation(&self, pane: &mut PaneState, conversation: bool) {
        const ROWS: usize = 12;
        const PAGES: u32 = 5;
        let round = if conversation { pane.session.clone() } else { String::new() };
        if pane.fill.0 != round {
            pane.fill = (round, 0);
        }
        if !conversation || pane.shown.len() >= ROWS || pane.fill.1 >= PAGES {
            return;
        }
        let mut engine = self.engine.borrow_mut();
        let more = engine.conversation(&pane.session).is_some_and(|c| c.has_more() && !c.loading());
        if more {
            pane.fill.1 += 1;
            engine.load_older(&pane.session);
        }
    }

    /// What a transcript's rows depend on among the preferences.
    pub(super) fn presentation_key(&self, session: &str) -> (i32, bool, bool, bool, (bool, bool, bool)) {
        let engine = self.engine.borrow();
        // The quiet line where agent messages were (#653) is drawn or not.
        let line = engine.chat_hidden_coordination(session) && engine.settings().boolean(crate::catalogue::COORDINATION_LINE, true);
        // The chat's own Tool activity (#653), else the global one.
        // The chat's view (#702): its own choice, Clean chat or the Host's.
        // Its Running box stands for a working agent's turn when no live
        // turn does, so a snapshot that starts or ends one draws it again.
        let conversation = engine.chat_view_conversation(session);
        let busy = conversation && engine.roster().find(session).is_some_and(|a| a.busy);
        // A stall puts the box in even where no turn would (#249).
        let stalled = busy && engine.roster().find(session).and_then(clarp_core::stall::stop_offered).is_some();
        (engine.chat_activity_mode(session), engine.show_when_ready(), self.prefs.borrow().timestamps, line, (conversation, busy, stalled))
    }

    /// Puts the live rows where the turn happened (`Presented::anchors`):
    /// after its prompt, before any row written after it began, below every
    /// row written before an entry began, and before unsent messages of
    /// one's own. A durable row that took over a message shows in that
    /// entry's place under the entry's key, so it is updated there, not
    /// inserted, and keeps that key while the chat is shown.
    pub(super) fn splice_live(&self, pane: &mut PaneState, live: &clarp_core::live_present::Presented, fresh: &mut Vec<Shown>, rows: &mut Vec<MessageRow>) {
        let mut placed: std::collections::HashMap<String, (Shown, MessageRow)> = std::collections::HashMap::new();
        for entry in live.entries.iter().filter(|e| !e.row.is_empty()) {
            if let Some(index) = fresh.iter().position(|(row, ..)| row.message.id == entry.row) {
                placed.insert(entry.row.clone(), (fresh.remove(index), rows.remove(index)));
            }
        }
        // Where the turn happened: after its prompt and what came before
        // it, before anything written once it began; unsent messages last.
        let messages: Vec<&clarp_core::protocol::Message> = fresh.iter().map(|(row, ..)| &row.message).collect();
        let sent = fresh.iter().rposition(|(row, ..)| !(row.message.pending || row.message.delivery_failed)).map_or(0, |i| i + 1);
        // Each entry at its own place: a turn the Host never settled splits
        // at the newer prompts its later items started after.
        let anchors: Vec<usize> = live.anchors(&messages).into_iter().map(|at| at.min(sent)).collect();
        let built: Vec<(Shown, MessageRow)> = live
            .entries
            .iter()
            .map(|entry| {
                if let Some((mut shown, row)) = placed.remove(&entry.row) {
                    pane.slots.insert(entry.row.clone(), entry.key.clone());
                    shown.3 = entry.key.clone();
                    return (shown, row);
                }
                (live_source(entry), pane.rows.live_row(entry))
            })
            .collect();
        // A durable row that held an entry's place keeps it once the turn
        // is gone from the live state, so it never moves.
        for shown in fresh.iter_mut() {
            if let Some(slot) = pane.slots.get(&shown.0.message.id) {
                shown.3 = slot.clone();
            }
        }
        // Last first, so the earlier places still hold; equal places keep
        // the entries' order.
        for ((source, row), at) in built.into_iter().zip(anchors).rev() {
            let at = at.min(fresh.len());
            fresh.insert(at, source);
            rows.insert(at, row);
        }
    }

    /// The quiet line where the Host left coordination between agents out
    /// (`hidden_coordination`, #653): "3 messages between agents" above the
    /// row that follows a run (`hidden_before`), and after the newest row
    /// for a run at the end (`hidden_after`). Opened, the chat is read again
    /// with every run shown for the visit. None when this device turned
    /// the line off, nor while the visit shows them.
    pub(super) fn splice_coordination(&self, pane: &mut PaneState, fresh: &mut Vec<Shown>, rows: &mut Vec<MessageRow>, kept: &mut std::collections::HashSet<String>) {
        let after = {
            let engine = self.engine.borrow();
            if !engine.chat_hidden_coordination(&pane.session) || engine.coordination_visit(&pane.session) || !engine.settings().boolean(crate::catalogue::COORDINATION_LINE, true) {
                return;
            }
            engine.conversation(&pane.session).and_then(|c| c.hidden_after().cloned())
        };
        let line = |anchor: &str, count: &clarp_core::json::Object| clarp_core::live_present::Entry {
            key: format!("{}{anchor}", crate::artifacts_view::COORDINATION_PREFIX),
            kind: clarp_core::live_present::Kind::Fold,
            status: "completed".into(),
            title: clarp_core::coordination::line(&clarp_core::coordination::Count::from_json(count)),
            expandable: true,
            ..Default::default()
        };
        let mut at = 0;
        while at < fresh.len() {
            if let Some(count) = fresh[at].0.message.hidden_before.clone() {
                let entry = line(&fresh[at].0.message.id, &count);
                kept.insert(entry.key.clone());
                rows.insert(at, pane.rows.live_row(&entry));
                fresh.insert(at, live_source(&entry));
                at += 1;
            }
            at += 1;
        }
        if let Some(count) = after {
            // After the newest row the Host sent, before unsent ones.
            let end = fresh.iter().rposition(|(row, ..)| !(row.message.pending || row.message.delivery_failed)).map_or(0, |i| i + 1);
            let entry = line("end", &count);
            kept.insert(entry.key.clone());
            rows.insert(end, pane.rows.live_row(&entry));
            fresh.insert(end, live_source(&entry));
        }
    }

    /// Puts each finished turn's fold where the turn is: its entries after
    /// its prompt, among the rows it keeps (every message, commentary
    /// too), in the turn's order. `kept` gathers the entries' keys.
    pub(super) fn splice_history(
        &self,
        pane: &mut PaneState,
        history: &clarp_core::history_fold::Folded,
        fresh: &mut Vec<Shown>,
        rows: &mut Vec<MessageRow>,
        kept: &mut std::collections::HashSet<String>,
    ) {
        use clarp_core::history_fold::Piece;
        for fold in &history.folds {
            let position = |fresh: &Vec<Shown>, id: &str| fresh.iter().position(|(row, ..)| row.message.id == id);
            // The turn's rows in its order, in the places they hold.
            if let Some((places, sources)) = clarp_core::history_fold::turn_order(fold, |id| position(&*fresh, id)) {
                let mut taken: Vec<(usize, (Shown, MessageRow))> = Vec::new();
                let mut by_index: Vec<usize> = sources.clone();
                by_index.sort_unstable_by(|a, b| b.cmp(a));
                for index in by_index {
                    taken.push((index, (fresh.remove(index), rows.remove(index))));
                }
                for (place, source) in places.into_iter().zip(sources) {
                    let at = taken.iter().position(|(index, _)| *index == source).expect("a taken row");
                    let (_, (shown, row)) = taken.swap_remove(at);
                    fresh.insert(place, shown);
                    rows.insert(place, row);
                }
            }
            let first_row = fold.pieces.iter().find_map(|p| if let Piece::Row(id) = p { position(fresh, id) } else { None });
            let mut at = fold
                .prompt
                .as_deref()
                .and_then(|id| position(fresh, id))
                .map(|i| i + 1)
                .or(first_row)
                .or_else(|| fold.next.as_deref().and_then(|id| position(fresh, id)))
                .unwrap_or(fresh.len());
            for piece in &fold.pieces {
                match piece {
                    Piece::Row(id) => {
                        if let Some(index) = position(fresh, id) {
                            at = index + 1;
                        }
                    }
                    Piece::Entry(entry) => {
                        kept.insert(entry.key.clone());
                        fresh.insert(at, live_source(entry));
                        rows.insert(at, pane.rows.live_row(entry));
                        at += 1;
                    }
                }
            }
        }
    }
}
