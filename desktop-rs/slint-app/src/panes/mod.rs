//! The panes as the window shows them: one `PaneView` per pane of the
//! engine's layout, each with its own transcript model, and the reports the
//! panes send back (where the keyboard is, whether the reader follows).

use std::rc::Rc;

use clarp_engine::Change;
use slint::{Model, ModelRc, VecModel};

use crate::view::{RowCache, Shown};
use crate::{MessageRow, PaneView};

mod layout;
mod live;
mod thinking;
mod transcript;

#[allow(unused_imports)]
pub(crate) use thinking::{ThinkingGroupSummary, ThinkingStep, summarize_thinking_group};

/// What a pane last told the window.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Report {
    pub follows: bool,
    pub at_end: bool,
    pub offset: f32,
    pub transcript_focused: bool,
    pub composer_focused: bool,
    /// The row across the top of the chat's view.
    pub top: i32,
}

impl Report {
    /// The reader is at the end of the chat and follows it: they scrolled,
    /// jumped or keyed their way there (each of which sets `follows` from
    /// where the chat then is), or never left. The chat being at its end
    /// alone is not enough: rows handed over or measured again below a
    /// reader scrolled up can bring the end into view for a frame without
    /// the reader going anywhere.
    pub fn reading_the_end(&self) -> bool {
        self.at_end && self.follows
    }
}

/// Structural fingerprint of a pane's live turn items so pure `Change::Live`
/// streaming token updates can patch only the active live row in place without
/// re-running history folding, presentation, `RowCache`, artifact cards, or
/// full transcript diffing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LiveShape {
    turn_id: String,
    conversation: bool,
    absorbed_rows: Vec<String>,
    hidden_rows: Vec<String>,
    stripped_calls: Vec<String>,
    entries: Vec<(String, String)>,
    live_box_open: bool,
}

impl LiveShape {
    fn of(live: &clarp_core::live_present::Presented, conversation: bool) -> Self {
        let mut absorbed_rows: Vec<String> = live.absorbed_rows.to_vec();
        absorbed_rows.sort_unstable();
        let mut hidden_rows: Vec<String> = live.hidden_rows.to_vec();
        hidden_rows.sort_unstable();
        let mut stripped_calls: Vec<String> = live.stripped_calls.iter().cloned().collect();
        stripped_calls.sort_unstable();
        let entries: Vec<(String, String)> = live.entries.iter().map(|e| (e.key.clone(), e.row.clone())).collect();
        let live_box_open = conversation
            && live.entries.first().is_some_and(|e| {
                e.kind == clarp_core::live_present::Kind::Fold && e.expanded && e.key.starts_with("live:fold:")
            });
        Self { turn_id: live.turn_id.clone(), conversation, absorbed_rows, hidden_rows, stripped_calls, entries, live_box_open }
    }
}

/// Builds a single-buffer change signature for one presented transcript row
/// without intermediate per-field `Vec<String>` / `format!` allocations.
fn row_signature(
    artifacts: &[serde_json::Value],
    row: &MessageRow,
    image_host: Option<&str>,
    pictures_landed: u64,
    lit: &std::collections::HashSet<String>,
    lit_key: &str,
) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(48);
    for (idx, a) in artifacts.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let id = a.get("artifact_id").and_then(serde_json::Value::as_str).unwrap_or_default();
        out.push_str(id);
        out.push('@');
        if let Some(updated) = a.get("updated_at") {
            let _ = write!(out, "{updated}");
        } else {
            out.push_str("null");
        }
    }
    out.push('|');
    for (idx, t) in row.tools.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let _ = write!(out, "{}:{}", t.narrated, t.explanation);
    }
    out.push('|');
    if row.blocks.iter().any(|b| b.kind == "images") {
        let _ = write!(out, "{}@{pictures_landed}", image_host.unwrap_or_default());
    }
    out.push('|');
    let _ = write!(
        out,
        "{}:{}:{}|{}|{}|{}:{}|",
        row.receipt.agent, row.receipt.kind, row.receipt.linked, row.prompt.expanded, row.status_due, row.work_key, row.work_open
    );
    if !row.error.id.is_empty() {
        out.push_str(&crate::turn_error_view::signature(&row.error));
    }
    out.push('|');
    if !lit.is_empty() && lit.contains(row.id.as_str()) {
        out.push_str(lit_key);
    }
    out
}

/// How many of a chat's latest rows get their tool calls explained.
const NARRATED_ROWS: usize = 40;

/// Cached transcript state for a recently viewed chat so switching back
/// restores parsed Markdown `MessageRow`s (`RowCache`) and measured
/// `HeightBook` heights without re-parsing Markdown or re-measuring off screen.
pub(crate) struct StashedChat {
    rows: RowCache,
    heights: crate::scroll_book::SavedHeights,
}

pub struct PaneState {
    pub id: String,
    pub session: String,
    pub messages: Rc<VecModel<MessageRow>>,
    shown: Vec<Shown>,
    /// Built rows reused while their source is unchanged.
    rows: RowCache,
    /// The rows' measured heights (the scrollbar's).
    book: crate::scroll_book::HeightBook,
    /// The presentation settings the rows were last presented with; a
    /// preference change re-presents only when these moved.
    #[allow(clippy::type_complexity)]
    presented_with: Option<(i32, bool, bool, bool, (bool, bool, bool))>,
    /// Conversation view (#702): older pages read this visit to fill a
    /// short screen, by the chat and view they were read for.
    fill: (String, u32),
    pub report: Report,
    pub draft: String,
    draft_set: i32,
    focus_composer: i32,
    focus_transcript: i32,
    to_latest: i32,
    scroll_request: i32,
    scroll_amount: f32,
    seek_request: i32,
    seek_index: i32,
    seek_down: bool,
    /// Bumped when the reader stops the chat's turn (`stop_session`).
    stopped: i32,
    /// Message search's mark (chat, row id) and its reveal request.
    marked: (String, String),
    reveal_request: i32,
    reveal_index: i32,
    /// The `@` being typed and the agents it may name.
    pub mention: Option<crate::mention_view::Open>,
    /// A mention closed with Escape stays closed while its `@` is typed on.
    pub mention_dismissed: Option<usize>,
    /// One more than where the cursor goes with the next `draft_set`.
    draft_cursor: i32,
    /// What `scroll_amount` counts: px (""), "pages" or a "row" to go to.
    scroll_kind: &'static str,
    view: PaneView,
    /// Each reply's artifact cards, updated in place: a card is never
    /// rebuilt under a click or a field that has the keyboard.
    cards: std::collections::HashMap<String, Rc<VecModel<crate::ArtifactItem>>>,
    /// Durable rows that took over live rows: row id → the place (key)
    /// they took, kept while the chat is shown so the row never moves.
    slots: std::collections::HashMap<String, String>,
    /// Unsent messages of one's own: when each was first shown (its status
    /// shows once `SEND_STATUS_GRACE` has passed).
    unsent: std::collections::HashMap<String, std::time::Instant>,
    /// The chat's latest row as last presented (its key and signature):
    /// a change while the reader is scrolled up is news (`view.news`).
    tail: Option<(String, String)>,
    /// Cached O(1) flags for `motion::sync`, `artifacts_view::sync_clock`, and
    /// in-place decoded picture patching so none of them scan unrelated panes.
    pub has_shimmer: bool,
    pub has_clock_artifact: bool,
    pub has_images: bool,
    /// Deferred refresh flags for panes in hidden workspace tabs (`!view.shown`),
    /// flushed immediately when the user switches back to that workspace.
    dirty_messages: bool,
    dirty_chrome: bool,
    /// Last live-turn structural shape for O(1) tail-only `Change::Live` updates.
    last_live_shape: Option<LiveShape>,
    /// Whether the last full presentation included a live turn error card.
    had_live_error: bool,
}

impl PaneState {
    pub fn is_shown(&self) -> bool {
        self.view.shown
    }

    fn new(id: &str) -> Self {
        let messages = Rc::new(VecModel::default());
        let book = crate::scroll_book::HeightBook::new();
        Self {
            id: id.to_owned(),
            session: String::new(),
            view: PaneView {
                id: id.into(),
                messages: ModelRc::from(messages.clone()),
                measure: ModelRc::from(book.measure.clone()),
                before: ModelRc::from(book.before.clone()),
                ..PaneView::default()
            },
            messages,
            shown: Vec::new(),
            rows: RowCache::default(),
            book,
            presented_with: None,
            fill: (String::new(), 0),
            report: Report { follows: true, at_end: true, ..Report::default() },
            draft: String::new(),
            draft_set: 0,
            focus_composer: 0,
            focus_transcript: 0,
            to_latest: 0,
            scroll_request: 0,
            scroll_kind: "",
            scroll_amount: 0.0,
            seek_request: 0,
            seek_index: 0,
            seek_down: false,
            stopped: 0,
            marked: (String::new(), String::new()),
            reveal_request: 0,
            reveal_index: 0,
            mention: None,
            mention_dismissed: None,
            draft_cursor: 0,
            cards: std::collections::HashMap::new(),
            slots: std::collections::HashMap::new(),
            unsent: std::collections::HashMap::new(),
            tail: None,
            has_shimmer: false,
            has_clock_artifact: false,
            has_images: false,
            dirty_messages: false,
            dirty_chrome: true,
            last_live_shape: None,
            had_live_error: false,
        }
    }
}

fn number(row: &serde_json::Map<String, serde_json::Value>, key: &str) -> f32 {
    row.get(key).and_then(serde_json::Value::as_f64).unwrap_or(0.0) as f32
}

fn text(row: &serde_json::Map<String, serde_json::Value>, key: &str) -> String {
    row.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_owned()
}

/// What a live row stands for among the transcript's rows: its key.
fn live_source(entry: &clarp_core::live_present::Entry) -> Shown {
    let source = clarp_core::presentation::PresentedRow {
        source_row: usize::MAX,
        message: clarp_core::protocol::Message { id: entry.key.clone(), ..Default::default() },
        body: entry.text.clone(),
        activity: false,
        tools: Vec::new(),
        display_cells: Vec::new(),
        activity_count: 0,
        group_ids: Vec::new(),
        group_label: String::new(),
        group_expanded: false,
        activity_inline: false,
        activity_label: String::new(),
        explanation_repeat: 0,
    };
    (source, entry.expanded, crate::live_view::signature(entry), entry.key.clone())
}

/// Conversation view (#727): an opened turn's work is one bordered box,
/// as on iOS. A finished turn's opened rows (its session rows and its fold's
/// steps) move under its reply; an opened Running box holds its steps. Each
/// row of a box is drawn as one band of it (`MessageRow.work-box`).
fn box_work(
    projection: &clarp_core::chat_view::Projection,
    history: &clarp_core::history_fold::Folded,
    live: Option<&clarp_core::live_present::Presented>,
    fresh: &mut Vec<Shown>,
    rows: &mut Vec<MessageRow>,
) {
    use clarp_core::chat_view::{self, WorkBox};
    use clarp_core::history_fold::Piece;
    use clarp_core::live_present::Kind;
    let mut boxes: Vec<WorkBox> = Vec::new();
    for (anchor, work) in projection.anchors.iter().filter(|(_, w)| w.open) {
        let trace = work.key.strip_prefix(chat_view::WORK_PREFIX).unwrap_or_default();
        if trace.is_empty() {
            continue;
        }
        let mut members: std::collections::HashSet<String> = fresh
            .iter()
            .filter(|(row, ..)| row.source_row != usize::MAX && row.message.trace_id == trace && !chat_view::in_conversation(&row.message))
            .map(|(row, ..)| row.message.id.clone())
            .collect();
        // The fold's own rows: its work row and steps, never its reply.
        for fold in history.folds.iter().filter(|f| chat_view::fold_turn(&f.key) == trace) {
            for piece in &fold.pieces {
                if let Piece::Entry(entry) = piece
                    && !(entry.kind == Kind::Message && entry.phase != "commentary")
                {
                    members.insert(entry.key.clone());
                }
            }
        }
        if !members.is_empty() {
            boxes.push(WorkBox { anchor: anchor.clone(), inside: false, members });
        }
    }
    // The Running box opened: its steps list inside it.
    if let Some(first) = live.and_then(|l| l.entries.first()).filter(|e| e.kind == Kind::Fold && e.expanded && e.key.starts_with("live:fold:")) {
        let members = live.map(|l| l.entries[1..].iter().map(|e| if e.row.is_empty() { e.key.clone() } else { e.row.clone() }).collect()).unwrap_or_default();
        boxes.push(WorkBox { anchor: first.key.clone(), inside: true, members });
    }
    if boxes.is_empty() {
        return;
    }
    let (order, edges) = {
        let ids: Vec<&str> = fresh.iter().map(|(row, ..)| row.message.id.as_str()).collect();
        chat_view::gather(&ids, &boxes)
    };
    let mut taken: Vec<Option<(Shown, MessageRow)>> = std::mem::take(fresh).into_iter().zip(std::mem::take(rows)).map(Some).collect();
    for (index, edge) in order.into_iter().zip(edges) {
        let (mut shown, mut row) = taken[index].take().expect("each row is drawn once");
        if edge != chat_view::Edge::None {
            row.work_box = edge.name().into();
            shown.2 = boxed_signature(&shown.2, edge.name());
        }
        fresh.push(shown);
        rows.push(row);
    }
}

/// A row's signature with its band of a work box: a row that enters or
/// leaves a box, or changes band, is drawn again.
fn boxed_signature(signature: &str, edge: &str) -> String {
    if edge.is_empty() { signature.to_owned() } else { format!("{signature}|box:{edge}") }
}

/// The live failed turn's card while no `/log` row says it yet
/// (docs/turn-errors.md): under its prompt, before any newer prompt and
/// before unsent messages of one's own.
fn splice_live_error(
    key: &str,
    error: &clarp_core::turn_error::TurnError,
    session: &str,
    plan: &clarp_core::turn_error::Plan,
    engine: &clarp_engine::Engine,
    fresh: &mut Vec<Shown>,
    rows: &mut Vec<MessageRow>,
) {
    let sent = fresh.iter().rposition(|(row, ..)| !(row.message.pending || row.message.delivery_failed)).map_or(0, |i| i + 1);
    let newer_prompt = fresh.iter().position(|(row, ..)| !error.message_id.is_empty() && row.message.id == error.message_id).and_then(|at| {
        fresh[at + 1..].iter().position(|(row, ..)| row.message.role == "user").map(|next| at + 1 + next)
    });
    let at = newer_prompt.unwrap_or(sent).min(sent);
    let source = clarp_core::presentation::PresentedRow {
        source_row: usize::MAX,
        message: clarp_core::protocol::Message {
            id: key.to_owned(),
            role: "assistant".into(),
            origin: "system".into(),
            trace_id: error.trace_id.clone(),
            turn_error: Some(error.clone()),
            ..Default::default()
        },
        body: String::new(),
        activity: false,
        tools: Vec::new(),
        display_cells: Vec::new(),
        activity_count: 0,
        group_ids: Vec::new(),
        group_label: String::new(),
        group_expanded: false,
        activity_inline: false,
        activity_label: String::new(),
        explanation_repeat: 0,
    };
    let mut row = crate::view::message_row(&source, false, &std::collections::HashSet::new(), session, None);
    row.error = crate::turn_error_view::finish(error, key, session, plan, engine);
    let signature = format!("turn-error|{}", crate::turn_error_view::signature(&row.error));
    rows.insert(at, row);
    fresh.insert(at, (source, false, signature, key.to_owned()));
}

/// One quiet line under each turn that did not complete, in the Host's
/// words (`turn_end_reason`, #731): drawn as the Host's own system lines are.
fn splice_turn_reasons(lines: &[clarp_core::turn_reason::Line], fresh: &mut Vec<Shown>, rows: &mut Vec<MessageRow>) {
    if lines.is_empty() {
        return;
    }
    let placed = {
        let shown: Vec<clarp_core::turn_reason::Shown<'_>> = fresh.iter().map(|(row, ..)| clarp_core::turn_reason::Shown::of(&row.message, &row.body)).collect();
        clarp_core::turn_reason::place(lines, &shown)
    };
    // Last first, so the earlier places still hold.
    for (at, line) in placed.into_iter().rev() {
        let source = clarp_core::presentation::PresentedRow {
            source_row: usize::MAX,
            message: clarp_core::protocol::Message { id: line.key.clone(), role: "system".into(), text: line.text.clone(), display_text: line.text.clone(), ..Default::default() },
            body: line.text.clone(),
            activity: false,
            tools: Vec::new(),
            display_cells: Vec::new(),
            activity_count: 0,
            group_ids: Vec::new(),
            group_label: String::new(),
            group_expanded: false,
            activity_inline: false,
            activity_label: String::new(),
            explanation_repeat: 0,
        };
        let row = crate::view::message_row(&source, false, &std::collections::HashSet::new(), "", None);
        rows.insert(at, row);
        fresh.insert(at, (source, false, format!("turn-reason|{}", line.text), line.key));
    }
}

/// Whether a live-row update changed only its non-empty elapsed-time metadata
/// (`live.meta`), which lives in a single fixed-height header line and cannot
/// alter the row's height.
fn same_height_live_tick(prev: &MessageRow, next: &MessageRow) -> bool {
    if prev.live.meta == next.live.meta || prev.live.meta.is_empty() != next.live.meta.is_empty() {
        return false;
    }
    let mut probe = next.clone();
    probe.live.meta = prev.live.meta.clone();
    *prev == probe
}

impl crate::App {
    /// Recording, live transcript preview, transcribing and playback, for every pane.
    pub fn voice_state(&self) {
        let (recording_session, playing) = crate::platform::audio::with(|audio| {
            (
                audio.recording().then(|| audio.recording_target()),
                audio.playing() || audio.paused(),
            )
        })
        .unwrap_or((None, false));
        let mut panes = self.pane_state.borrow_mut();
        for index in 0..panes.len() {
            let pane = &mut panes[index];
            let session = pane.session.clone();
            let (transcribing, live_preview) = crate::platform::audio::with(|audio| {
                (
                    audio.transcriptions_for_session(&session),
                    audio.live_transcript_for_session(&session),
                )
            })
            .unwrap_or((0, String::new()));
            let recording = recording_session.as_deref() == Some(session.as_str());
            let live_transcript: slint::SharedString = if recording {
                live_preview.into()
            } else {
                slint::SharedString::new()
            };
            if pane.view.transcribing == transcribing
                && pane.view.recording == recording
                && pane.view.playing == playing
                && pane.view.live_transcript == live_transcript
            {
                continue;
            }
            pane.view.transcribing = transcribing;
            pane.view.recording = recording;
            pane.view.live_transcript = live_transcript;
            pane.view.playing = playing;
            let view = self.pane_view(pane);
            pane.view = view.clone();
            self.panes.set_row_data(index, view);
        }
    }
}

