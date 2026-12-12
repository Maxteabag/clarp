//! Artifact cards in the chat: thin Slint bridge bindings over
//! [`clarp_presenter::artifacts`].

use std::time::{Duration, Instant};

use clarp_core::tr;
use clarp_engine::{Change, Engine};
use clarp_presenter::artifacts::{
    self as presenter, CardHintInput, number, text,
};
use serde_json::Value;
use slint::{ComponentHandle, Model};

#[allow(unused_imports)]
pub(crate) use clarp_presenter::artifacts::{badge, card_label, host_path, is_report};
pub use clarp_presenter::artifacts::{clock_now, countdown};

use crate::{App, AppWindow, ArtifactBridge, ArtifactItem, ArtifactOption, CardHint};

// i18n-screen: artifacts

mod browser;
mod downloads;
mod navigation;
mod pictures;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use browser::{
    html_report, open, open_in_browser, open_in_browser_here, rich_html, serve_html_url,
    settle_hydration,
};
pub use downloads::settle_downloads;
pub(crate) use downloads::open_artifact_externally;
pub use navigation::{
    COORDINATION_PREFIX, activate, card_rect, has_cards, image_key,
    image_view_moved, leave, nudge, on_screen, open_image, receipt_linked, seeking,
    selected, selected_hints, show_decision, show_work, step, stop, take_return, tile, toggle_live,
};
#[cfg(feature = "e2e")]
pub use navigation::{card_heights, selectables};
#[cfg(test)]
pub(crate) use navigation::work_target;
pub use pictures::{pictures_landed, with_images};
pub(crate) use pictures::{give_back_freed_memory, matches_media_path, trim_caches};

use browser::opens_in_browser;
use downloads::POSTERS;
use navigation::{SEEK, card_shown, hint_clicked};

/// Maps pure [`presenter::ArtifactCardVm`] into a Slint [`ArtifactItem`].
pub fn artifact_item(artifact: &Value) -> ArtifactItem {
    let vm = presenter::project_artifact_card(artifact, opens_in_browser);
    let options: Vec<ArtifactOption> = vm
        .options
        .into_iter()
        .map(|o| ArtifactOption {
            id: o.id.into(),
            label: o.label.into(),
            detail: o.detail.into(),
            recommended: o.recommended,
        })
        .collect();
    let head: Vec<slint::SharedString> = vm.head.into_iter().map(slint::SharedString::from).collect();
    let first_row: Vec<slint::SharedString> =
        vm.first_row.into_iter().map(slint::SharedString::from).collect();
    let mut item = ArtifactItem {
        id: vm.id.into(),
        label: vm.label.into(),
        kind: vm.kind.into(),
        outcome: vm.outcome.into(),
        failed: vm.failed,
        badge: vm.badge.into(),
        badge_failed: vm.badge_failed,
        title: vm.title.into(),
        summary: vm.summary.into(),
        progress: vm.progress.into(),
        form: vm.form,
        browser: vm.browser,
        action: vm.action.into(),
        repo: vm.repo.into(),
        current: vm.current.into(),
        current_blocked: vm.current_blocked,
        progress_value: vm.progress_value,
        progress_count: vm.progress_count.into(),
        revision: vm.revision.into(),
        release_state: vm.release_state.into(),
        file_info: vm.file_info.into(),
        media_length: vm.media_length.into(),
        media_seconds: vm.media_seconds,
        media_state: vm.media_state.into(),
        media_started: vm.media_started,
        media_text: vm.media_text.into(),
        files: vm.files.into(),
        additions: vm.additions.into(),
        deletions: vm.deletions.into(),
        preview: vm.preview.into(),
        sources: vm.sources.into(),
        spec_state: vm.spec_state.into(),
        question: vm.question.into(),
        context: vm.context.into(),
        approval: vm.approval,
        options: if options.is_empty() {
            slint::ModelRc::default()
        } else {
            slint::ModelRc::new(slint::VecModel::from(options))
        },
        pending: vm.pending,
        chosen: vm.chosen,
        allow_custom: vm.allow_custom,
        meta: vm.meta.into(),
        resolved: vm.resolved.into(),
        resolved_ok: vm.resolved_ok,
        answer: vm.answer.into(),
        draft: vm.draft.into(),
        delivery: vm.delivery.into(),
        data_note: vm.data_note.into(),
        head: if head.is_empty() {
            slint::ModelRc::default()
        } else {
            slint::ModelRc::new(slint::VecModel::from(head))
        },
        first_row: if first_row.is_empty() {
            slint::ModelRc::default()
        } else {
            slint::ModelRc::new(slint::VecModel::from(first_row))
        },
        rows_count: vm.rows_count.into(),
        countdown_note: vm.countdown_note.into(),
        countdown_cancelled: vm.countdown_cancelled,
        countdown_set: vm.countdown_set,
        countdown_at: vm.countdown_at,
        countdown_line: vm.countdown_line.into(),
        ..ArtifactItem::default()
    };
    if !vm.note.is_empty() {
        item.note_styled = crate::view::styled(&vm.note, false);
        item.note = vm.note.into();
    }
    item
}

/// What the window holds for the cards beyond the artifacts.
pub struct CardState<'a> {
    pub cursor: &'a str,
    pub choices: &'a std::collections::HashMap<String, i32>,
    pub drafts: &'a std::collections::HashMap<String, String>,
    pub editing: &'a str,
    pub seen_pending: &'a std::collections::HashSet<String>,
}

fn media_fields(item: &mut ArtifactItem) {
    let Some(media) = crate::platform::audio::with(|audio| audio.media().cloned()).flatten() else {
        return;
    };
    if media.artifact != item.id.as_str() {
        return;
    }
    use crate::platform::audio::MediaState;
    let (state, said, action) = match &media.state {
        // i18n: audio card, state while the audio loads
        MediaState::Preparing => ("preparing", tr!("Preparing audio…"), tr!("verb" => "Play")),
        // i18n: audio card, state (verb, ongoing) and its button (imperative verb)
        MediaState::Playing => ("playing", tr!("Playing"), tr!("verb" => "Pause")),
        // i18n: audio card, state (past participle) and its button (imperative verb)
        MediaState::Paused => ("paused", tr!("Paused"), tr!("verb" => "Play")),
        // i18n: audio card button after playback failed (imperative verb)
        MediaState::Failed(why) => ("failed", why.clone(), tr!("verb" => "Play")),
    };
    item.media_state = state.into();
    item.media_text = said.into();
    item.action = action.into();
    item.media_played = media.played.as_secs() as i32;
    item.media_started = match media.since {
        Some(since) => clock_now() - since.elapsed().as_secs() as i32,
        None => -1,
    };
}

fn media_snapshot() -> String {
    crate::platform::audio::with(|audio| {
        audio
            .media()
            .map(|m| format!("{}{:?}{}", m.artifact, m.state, m.played.as_millis()))
    })
    .flatten()
    .unwrap_or_default()
}

thread_local! {
    static MEDIA_SHOWN: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static ARMED_DELETE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

pub fn media_changed(app: &App) {
    let now = media_snapshot();
    if MEDIA_SHOWN.with(|m| *m.borrow() != now) {
        MEDIA_SHOWN.with(|m| *m.borrow_mut() = now);
        app.refresh(&[Change::Updates]);
    }
}

pub fn card(artifact: &Value, engine: &Engine, state: &CardState) -> ArtifactItem {
    let overrides = crate::commands::overrides_of(engine);
    card_with_overrides(artifact, engine, state, &overrides)
}

pub fn card_with_overrides(
    artifact: &Value,
    engine: &Engine,
    state: &CardState,
    overrides: &crate::keymap::Overrides,
) -> ArtifactItem {
    let mut item = artifact_item(artifact);
    item.selected = !state.cursor.is_empty() && item.id == state.cursor;
    item.status_text = engine.artifact_status(&item.id).into();
    item.status_tone = engine.artifact_status_tone(&item.id).name().into();
    if item.kind == "audio" && !item.action.is_empty() {
        media_fields(&mut item);
    }
    if let Some(poster) = POSTERS.with(|p| p.borrow_mut().get_cloned(item.id.as_str())) {
        item.poster = poster;
        item.has_poster = true;
    }
    if item.pending {
        let choices = item.options.row_count() + usize::from(item.allow_custom);
        item.chosen = state
            .choices
            .get(item.id.as_str())
            .copied()
            .filter(|c| (*c as usize) < choices)
            .unwrap_or(-1);
        item.draft = state
            .drafts
            .get(item.id.as_str())
            .cloned()
            .unwrap_or_default()
            .into();
        item.editing = item.allow_custom && state.editing == item.id.as_str();
    }
    item.keep_line = (item.pending && !item.meta.is_empty())
        || !item.delivery.is_empty()
        || state.seen_pending.contains(item.id.as_str());
    item.hints = slint::ModelRc::new(slint::VecModel::from(card_hints(&item, overrides)));
    if item.kind == "render_spec" && !item.spec_state.is_empty() {
        let form = engine.render_spec(&item.id);
        crate::form_view::spec_fields(
            &mut item,
            form,
            artifact.get("answered_label").and_then(Value::as_str),
        );
    }
    item
}

fn card_key(action: &str, overrides: &crate::keymap::Overrides) -> String {
    let default = match action {
        "artifact-open" => "O",
        "artifact-discard" => "Del",
        "artifact-back" => "Left",
        "artifact-forward" => "Right",
        "artifact-stop" => "S",
        _ => "",
    };
    crate::keymap::shown_or("pane", action, overrides, default)
}

fn card_hints(item: &ArtifactItem, overrides: &crate::keymap::Overrides) -> Vec<CardHint> {
    let armed_delete = ARMED_DELETE.with(|a| a.borrow().as_deref() == Some(item.id.as_str()));
    let input = CardHintInput {
        id: item.id.as_str(),
        kind: item.kind.as_str(),
        pending: item.pending,
        approval: item.approval,
        allow_custom: item.allow_custom,
        editing: item.editing,
        chosen: item.chosen,
        option_labels: item.options.iter().map(|o| o.label.to_string()).collect(),
        action: item.action.as_str(),
        browser: item.browser,
        armed_delete,
    };
    presenter::project_card_hints(&input, |action| card_key(action, overrides))
        .into_iter()
        .map(|h| CardHint {
            key: h.key.into(),
            label: h.label.into(),
            action: h.action.into(),
            chosen: h.chosen,
        })
        .collect()
}

pub fn update_cards(model: &slint::VecModel<ArtifactItem>, cards: Vec<ArtifactItem>) {
    let same = model.row_count() == cards.len()
        && cards
            .iter()
            .enumerate()
            .all(|(i, c)| model.row_data(i).is_some_and(|m| m.id == c.id));
    if !same {
        model.set_vec(cards);
        return;
    }
    for (index, mut card) in cards.into_iter().enumerate() {
        if let Some(old) = model.row_data(index) {
            crate::model_sync::reuse_nested_model_rc(&old.hints, &mut card.hints);
            crate::model_sync::reuse_nested_model_rc(&old.options, &mut card.options);
            crate::model_sync::reuse_nested_model_rc(&old.head, &mut card.head);
            crate::model_sync::reuse_nested_model_rc(&old.first_row, &mut card.first_row);
            if old != card {
                model.set_row_data(index, card);
            }
        }
    }
}

pub fn choose(app: &App, id: &str, index: i32) {
    let Some(card) = card_item(app, id).filter(|c| c.pending) else {
        return;
    };
    let options = card.options.row_count();
    if index < 0 || index as usize > options || (index as usize == options && !card.allow_custom) {
        return;
    }
    app.artifact_choices.borrow_mut().insert(id.to_owned(), index);
    *app.artifact_editing.borrow_mut() = if index as usize == options {
        id.to_owned()
    } else {
        String::new()
    };
    *app.artifact_cursor.borrow_mut() = id.to_owned();
    app.refresh(&[Change::Updates]);
}

pub fn card_item(app: &App, id: &str) -> Option<ArtifactItem> {
    app.active_messages()?
        .iter()
        .flat_map(|row| row.artifacts.iter().collect::<Vec<_>>())
        .find(|a| a.id == id)
}

pub fn send(app: &App, id: &str) {
    let Some(artifact) = artifact(app, id) else {
        return;
    };
    let Some(card) = card_item(app, id).filter(|c| c.pending) else {
        return;
    };
    let decision = artifact.get("decision").cloned().unwrap_or(Value::Null);
    let own = card.allow_custom && card.chosen == card.options.row_count() as i32;
    if own {
        let written: String = app
            .artifact_drafts
            .borrow()
            .get(id)
            .map(|d| d.trim().chars().take(4000).collect())
            .unwrap_or_default();
        if written.is_empty() {
            // i18n: decision card status: Send was pressed with the own-answer field empty
            app.engine
                .borrow_mut()
                // i18n: Artifact question form, validation message prompting the user to write a custom answer
                .set_artifact_problem(id, &tr!("Choose an answer first: write one"));
            app.refresh(&[Change::Updates]);
            return;
        }
        app.artifact_editing.borrow_mut().clear();
        app.focus_transcript();
        app.engine.borrow_mut().send_decision(
            id,
            &text(&decision, "decision_id"),
            "resolve",
            serde_json::json!({"answer": {"text": written}}),
            number(&decision, "revision"),
        );
        pump();
        return;
    }
    let Some(option) = usize::try_from(card.chosen)
        .ok()
        .and_then(|i| card.options.row_data(i))
    else {
        // i18n: decision card status: Send was pressed before an answer was chosen (keys 1 to 9 choose)
        app.engine
            .borrow_mut()
            // i18n: Artifact question form, validation message prompting selection with a number key
            .set_artifact_problem(id, &tr!("Choose an answer first (1-9)"));
        app.refresh(&[Change::Updates]);
        return;
    };
    let body = if card.approval {
        serde_json::json!({"choice": if option.id == "yes" { "accepted" } else { "rejected" }})
    } else {
        serde_json::json!({"answer": {"option_id": option.id.as_str()}})
    };
    app.engine.borrow_mut().send_decision(
        id,
        &text(&decision, "decision_id"),
        "resolve",
        body,
        number(&decision, "revision"),
    );
    pump();
}

pub fn discard(app: &App, id: &str) {
    let Some(artifact) = artifact(app, id) else {
        return;
    };
    let kind = text(&artifact, "type");
    if matches!(kind.as_str(), "decision" | "question") {
        if !card_item(app, id).is_some_and(|c| c.pending) {
            return;
        }
        let decision = artifact.get("decision").cloned().unwrap_or(Value::Null);
        app.engine.borrow_mut().send_decision(
            id,
            &text(&decision, "decision_id"),
            "dismiss",
            serde_json::json!({}),
            number(&decision, "revision"),
        );
        pump();
        return;
    }
    let already_armed = ARMED_DELETE.with(|a| a.borrow().as_deref() == Some(id));
    if !already_armed {
        ARMED_DELETE.with(|a| *a.borrow_mut() = Some(id.to_owned()));
        *app.artifact_cursor.borrow_mut() = id.to_owned();
        app.refresh(&[Change::Updates]);
        return;
    }
    ARMED_DELETE.with(|a| *a.borrow_mut() = None);
    let updated_at = number(&artifact, "updated_at");
    app.engine.borrow_mut().discard_artifact(id, updated_at);
    pump();
}

fn pump() {
    if let Some(app) = crate::app() {
        crate::pump_now(&app);
    }
}

fn artifact(app: &App, id: &str) -> Option<Value> {
    let found = app.engine.borrow().artifact_by_id(id);
    if found.is_none() {
        eprintln!("clarp-slint: no artifact {id}");
    }
    found
}

pub fn plan_steps_markdown(app: &App, artifact_id: &str) -> String {
    let Some(artifact) = artifact(app, artifact_id) else {
        return String::new();
    };
    presenter::plan_steps_markdown(&artifact)
}

pub fn detail(app: &App, id: &str) -> Option<clarp_core::json::Object> {
    let (artifact, hydration, report) = {
        let engine = app.engine.borrow();
        let artifact = engine.artifact_by_id(id)?;
        let hydration = engine.artifact_hydration(id);
        let report = engine.report_for_artifact(id);
        (artifact, hydration, report)
    };
    presenter::project_artifact_detail(&artifact, id, hydration, report, opens_in_browser)
}

pub fn bind(window: &AppWindow) {
    let bridge = window.global::<ArtifactBridge>();
    bridge.on_countdown_phase(|target, now| countdown(i64::from(target), i64::from(now)).0.into());
    bridge.on_countdown_clock(|target, now| countdown(i64::from(target), i64::from(now)).1.into());
    bridge.on_media_position(|played, started, now| {
        let seconds = played + if started >= 0 { (now - started).max(0) } else { 0 };
        format!("{}:{:02}", seconds / 60, seconds % 60).into()
    });
    bridge.set_now(clock_now());
    bridge.on_link_clicked(|url| crate::open_link(&url));
    bridge.on_hint(|id, action| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            hint_clicked(&app, &window, &id, &action);
        }
    });
    bridge.on_image_clicked(|key, index| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open_image(&app, &window, &key, index);
        }
    });
    bridge.on_reader_moved(|| {
        SEEK.with(|s| s.borrow_mut().take());
    });
    bridge.on_card_shown(|id, x, top, width, height, view_top, view_bottom| {
        card_shown(&id, x, top, width, height, view_top, view_bottom)
    });
    bridge.on_choose(|id, index| {
        if let Some(app) = crate::app() {
            choose(&app, &id, index);
        }
    });
    bridge.on_send(|id| {
        if let Some(app) = crate::app() {
            send(&app, &id);
        }
    });
    bridge.on_draft_edited(|id, text| {
        if let Some(app) = crate::app() {
            app.artifact_drafts
                .borrow_mut()
                .insert(id.to_string(), text.to_string());
        }
    });
    bridge.on_editing_changed(|id, editing| {
        if let Some(app) = crate::app()
            && !editing
            && *app.artifact_editing.borrow() == id.as_str()
        {
            app.artifact_editing.borrow_mut().clear();
            app.refresh(&[Change::Updates]);
        }
    });
    bridge.on_discard(|id| {
        if let Some(app) = crate::app() {
            discard(&app, &id);
        }
    });
    bridge.on_open(|id| {
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            open(&app, &window, &id);
        }
    });
    wake_tracking();
}

pub fn sync_clock(app: &App) {
    let active = needs_clock(app) || !app.artifact_cursor.borrow().is_empty();
    CLOCK.with(|clock| {
        let mut slot = clock.borrow_mut();
        match (active, slot.is_some()) {
            (true, false) => {
                let timer = slint::Timer::default();
                timer.start(slint::TimerMode::Repeated, Duration::from_millis(500), || {
                    let (Some(window), Some(app)) = (crate::window(), crate::app()) else {
                        return;
                    };
                    let want_clock = needs_clock(&app);
                    if want_clock {
                        let bridge = window.global::<ArtifactBridge>();
                        let now = clock_now();
                        if bridge.get_now() != now {
                            bridge.set_now(now);
                        }
                    }
                    let cursor = app.artifact_cursor.borrow().clone();
                    if !cursor.is_empty()
                        && app.overlay.borrow().is_empty()
                        && selected(&app).is_none()
                        && app.artifact_editing.borrow().is_empty()
                        && !seeking()
                    {
                        app.artifact_cursor.borrow_mut().clear();
                        app.refresh(&[Change::Updates]);
                        crate::commands::show_hints(&app, &window);
                    }
                    if !want_clock && app.artifact_cursor.borrow().is_empty() {
                        CLOCK.with(|c| {
                            c.borrow_mut().take();
                        });
                    }
                });
                *slot = Some(timer);
            }
            (false, true) => {
                *slot = None;
            }
            _ => {}
        }
    });
}

const TRACK_WINDOW: Duration = Duration::from_millis(1500);

pub fn wake_tracking() {
    let deadline = Instant::now() + TRACK_WINDOW;
    TRACK_UNTIL.with(|u| u.set(Some(deadline)));
    if TRACK_STOP.with(|slot| slot.borrow().is_some()) {
        return;
    }
    if let Some(window) = crate::window() {
        let bridge = window.global::<ArtifactBridge>();
        if !bridge.get_tracking_cards() {
            bridge.set_tracking_cards(true);
        }
    }
    arm_tracking_stop(TRACK_WINDOW);
}

fn arm_tracking_stop(wait: Duration) {
    TRACK_STOP.with(|slot| {
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::SingleShot, wait, || {
            if seeking() {
                TRACK_UNTIL.with(|u| u.set(Some(Instant::now() + TRACK_WINDOW)));
                arm_tracking_stop(TRACK_WINDOW);
                return;
            }
            if let Some(until) = TRACK_UNTIL.with(std::cell::Cell::get) {
                let now = Instant::now();
                if now < until {
                    arm_tracking_stop(until - now);
                    return;
                }
            }
            TRACK_UNTIL.with(|u| u.set(None));
            TRACK_STOP.with(|s| {
                s.borrow_mut().take();
            });
            if let Some(window) = crate::window() {
                window.global::<ArtifactBridge>().set_tracking_cards(false);
            }
        });
        *slot.borrow_mut() = Some(timer);
    });
}

fn needs_clock(app: &App) -> bool {
    let Ok(panes) = app.pane_state.try_borrow() else {
        return true;
    };
    panes.iter().any(|pane| pane.is_shown() && pane.has_clock_artifact)
}

thread_local! {
    static CLOCK: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
    static TRACK_STOP: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
    static TRACK_UNTIL: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}
