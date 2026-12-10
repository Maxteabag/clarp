use clarp_core::presentation::PresentedRow;
use slint::{ModelRc, SharedString, VecModel};

use crate::{MessageBlock, MessageRow, ToolRow};
use super::markdown::{Highlight, with_highlight};
use super::{coalesce_plain_prose, prompt_open};

pub(crate) type Shown = (PresentedRow, bool, String, String);

thread_local! {
    /// Rows the transcripts updated in place and inserted, since start.
    static SYNC_STATS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// (updated in place, inserted) rows across the transcripts so far.
pub(crate) fn sync_stats() -> (usize, usize) {
    SYNC_STATS.with(std::cell::Cell::get)
}

/// Records an in-place row update performed on the fast live-streaming path.
pub(crate) fn record_in_place_update() {
    SYNC_STATS.with(|s| s.set((s.get().0 + 1, s.get().1)));
}

/// Synchronizes `old`'s backing `VecModel<MessageBlock>` in place from `new`
/// so streaming token updates touch only the growing tail block and keep
/// earlier paragraph, code, table, and image widgets alive without teardown.
pub(crate) fn reuse_message_blocks(old: &ModelRc<MessageBlock>, new: &mut ModelRc<MessageBlock>) -> bool {
    crate::model_sync::reuse_nested_model_rc_with(old, new, |old_b, new_b| {
        if old_b.kind != new_b.kind {
            return false;
        }
        let mut nested = false;
        nested |= crate::model_sync::reuse_nested_model_rc(&old_b.code_marks, &mut new_b.code_marks);
        nested |= crate::model_sync::reuse_nested_model_rc(&old_b.images, &mut new_b.images);
        nested |= crate::model_sync::reuse_nested_model_rc(&old_b.columns, &mut new_b.columns);
        nested |= crate::model_sync::reuse_nested_model_rc_with(&old_b.rows, &mut new_b.rows, |old_r, new_r| {
            crate::model_sync::reuse_nested_model_rc(&old_r.cells, &mut new_r.cells)
        });
        nested
    })
}

/// Preserves existing nested `ModelRc` handles on a `MessageRow` (`blocks`,
/// `tools`, `cells`, `live.lines`, `live.letters`, `error.actions`), diffing
/// their backing `VecModel`s in place. Returns `true` if any nested model
/// changed.
pub(crate) fn reuse_message_row_models(old: &MessageRow, new: &mut MessageRow) -> bool {
    let mut changed = false;
    changed |= reuse_message_blocks(&old.blocks, &mut new.blocks);
    changed |= crate::model_sync::reuse_nested_model_rc(&old.tools, &mut new.tools);
    changed |= crate::model_sync::reuse_nested_model_rc_with(&old.cells, &mut new.cells, |old_c, new_c| {
        crate::model_sync::reuse_nested_model_rc(&old_c.lines, &mut new_c.lines)
    });
    changed |= crate::model_sync::reuse_nested_model_rc(&old.live.lines, &mut new.live.lines);
    changed |= crate::model_sync::reuse_nested_model_rc(&old.live.letters, &mut new.live.letters);
    changed |= crate::model_sync::reuse_nested_model_rc(&old.error.actions, &mut new.error.actions);
    changed
}

/// What it did: rows (removed, inserted, updated in place), invoking
/// `on_in_place_nested` for any row whose nested `VecModel` mutated in place
/// so `HeightBook` can re-measure its height even when scalar fields stayed equal.
pub(crate) fn sync_rows(
    model: &VecModel<MessageRow>,
    shown: &mut Vec<Shown>,
    fresh: Vec<Shown>,
    rows: Vec<MessageRow>,
    mut on_in_place_nested: impl FnMut(&str),
) -> (usize, usize, usize) {
    use slint::Model;
    let prefix = shown.iter().zip(&fresh).take_while(|(a, b)| a.3 == b.3).count();
    let most = shown.len().min(fresh.len()) - prefix;
    let suffix = shown.iter().rev().zip(fresh.iter().rev()).take(most).take_while(|(a, b)| a.3 == b.3).count();
    let mut rows: Vec<Option<MessageRow>> = rows.into_iter().map(Some).collect();
    let mut updated = 0;
    for index in (0..prefix).chain(fresh.len() - suffix..fresh.len()) {
        let old = if index < prefix { index } else { index + shown.len() - fresh.len() };
        if shown[old] != fresh[index] {
            updated += 1;
            let mut next = rows[index].take().expect("each row is used once");
            let mut skip_outer = false;
            if let Some(prev) = model.row_data(old)
                && prev.id == next.id
            {
                let nested_changed = reuse_message_row_models(&prev, &mut next);
                if prev == next {
                    if nested_changed {
                        on_in_place_nested(next.id.as_str());
                    }
                    skip_outer = true;
                }
            }
            if !skip_outer {
                model.set_row_data(old, next);
            }
            record_in_place_update();
        }
    }
    let (old_middle, new_middle) = (shown.len() - prefix - suffix, fresh.len() - prefix - suffix);
    for _ in 0..old_middle {
        model.remove(prefix);
    }
    for (offset, row) in rows[prefix..prefix + new_middle].iter_mut().enumerate() {
        model.insert(prefix + offset, row.take().expect("each row is used once"));
        SYNC_STATS.with(|s| s.set((s.get().0, s.get().1 + 1)));
    }
    *shown = fresh;
    (old_middle, new_middle, updated)
}

pub(crate) fn tool_row(tool: &serde_json::Value) -> ToolRow {
    let text = |key: &str| tool.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_owned();
    let first = |keys: &[&str], fallback: &str| {
        keys.iter().map(|k| text(k)).find(|v| !v.is_empty()).unwrap_or_else(|| fallback.to_owned())
    };
    let mut detail = Vec::new();
    if !text("command").is_empty() {
        detail.push(text("command"));
    } else if let Some(input) = tool.get("input") {
        detail.push(input.as_str().map_or_else(|| serde_json::to_string_pretty(input).unwrap_or_default(), str::to_owned));
    }
    // A refused tool's result reads as its reason, without the tags.
    let result = text("result");
    if !result.is_empty() {
        detail.push(clarp_core::live_present::refusal(&result).unwrap_or(result));
    }
    ToolRow {
        name: first(&["name", "action"], "Tool").into(),
        summary: first(&["summary", "description", "file_path"], "").into(),
        status: first(&["status"], "recorded").into(),
        detail: detail.join("\n\n").into(),
        ..ToolRow::default()
    }
}

/// How long a message of one's own may stay unsent before its bubble says
/// so ("Sending…"): the iPhone's 1.75 s (clarp-ios 7bdc0d3). Most sends are
/// confirmed well within it: the bubble is drawn at its final size straight
/// away instead of with a status line that is gone a moment later. A send
/// that will not be confirmed shows at once: the desktop never retries one
/// by itself, so that is a failed send ("Not delivered", on an error or the
/// delivery timeout).
pub(crate) const SEND_STATUS_GRACE: std::time::Duration = std::time::Duration::from_millis(1750);

/// Queued-turn labels (the composer's line, the explorer's and overview's
/// counts) wait the same grace period before a rise shows: a send queued
/// behind a turn is most often taken at once. A fall shows at once, and a
/// chat's count is shown as it is the first time it is seen.
#[derive(Default)]
pub(crate) struct QueueGrace {
    /// Session → the count shown, and since when a higher one has waited.
    shown: std::collections::HashMap<String, (i32, Option<std::time::Instant>)>,
}

impl QueueGrace {
    /// The count to show for `actual` at `now`, and how long until a rise
    /// still waiting is due (to look again then).
    pub(crate) fn shown(&mut self, session: &str, actual: i32, now: std::time::Instant) -> (i32, Option<std::time::Duration>) {
        let entry = self.shown.entry(session.to_owned()).or_insert((actual, None));
        if actual <= entry.0 {
            *entry = (actual, None);
            return (actual, None);
        }
        let since = *entry.1.get_or_insert(now);
        match send_status_due(now.duration_since(since)) {
            Ok(()) => {
                *entry = (actual, None);
                (actual, None)
            }
            Err(left) => (entry.0, Some(left)),
        }
    }
}

thread_local! {
    static QUEUE_GRACE: std::cell::RefCell<QueueGrace> = std::cell::RefCell::default();
    /// Sessions with a refresh already set for a waiting rise.
    static QUEUE_DUE: std::cell::RefCell<std::collections::HashSet<String>> = std::cell::RefCell::default();
}

/// The queued-turn count `session`'s labels show (`QueueGrace`); a rise
/// still waiting brings the labels up to date once it is due.
pub(crate) fn queued_shown(session: &str, actual: i32) -> i32 {
    let (shown, wait) = QUEUE_GRACE.with(|g| g.borrow_mut().shown(session, actual, std::time::Instant::now()));
    if let Some(left) = wait
        && QUEUE_DUE.with(|d| d.borrow_mut().insert(session.to_owned()))
    {
        let session = session.to_owned();
        slint::Timer::single_shot(left + std::time::Duration::from_millis(10), move || {
            QUEUE_DUE.with(|d| d.borrow_mut().remove(&session));
            if let Some(app) = crate::app() {
                app.refresh(&[clarp_engine::Change::Roster, clarp_engine::Change::Composer(session)]);
            }
        });
    }
    shown
}

/// Whether an unsent message's status is due after `pending_for`, or how
/// long until it is.
pub(crate) fn send_status_due(pending_for: std::time::Duration) -> Result<(), std::time::Duration> {
    if pending_for >= SEND_STATUS_GRACE { Ok(()) } else { Err(SEND_STATUS_GRACE - pending_for) }
}

/// "HH:MM" in local time for an RFC 3339 stamp.
pub(crate) fn message_stamp(timestamp: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(timestamp)
        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}

pub(crate) fn message_row(
    row: &clarp_core::presentation::PresentedRow,
    always_show_tools: bool,
    expanded: &std::collections::HashSet<String>,
    session: &str,
    image_host: Option<&str>,
) -> MessageRow {
    let m = &row.message;
    // A row the Host writes itself (role "system", e.g. "Now on Codex ·
    // GPT-5.5. The conversation came along." after a backend move) reads as
    // a quiet line, not as the agent's reply. Notices that only carry origin
    // "system" (a failed turn) stay as they are, so a failure stays loud,
    // except a turn whose process was ended from outside (`failure_kind`
    // `ended_from_outside`, contract 191): that is no fault of the tool or
    // the agent, so it reads as the Host's quiet line too.
    // A failure the Host explains (`turn_error_explained`) is its card.
    let author = if row.activity {
        "activity"
    } else if m.turn_error.is_some() && m.role != "user" && !m.automated {
        "error"
    } else if m.role == "user" {
        "user"
    } else if m.role == "system" || m.failure_kind == clarp_core::protocol::ENDED_FROM_OUTSIDE {
        "system"
    } else {
        "assistant"
    };
    // A reply is only ever its written form: a row whose voice markup was
    // all there was shows nothing rather than the tags.
    let text = if row.body.is_empty() && !row.activity && author == "user" { m.text.clone() } else { row.body.clone() };
    // A reply that holds a spoken part shows it as a quiet summary line
    // above its written part (#823); spoken only, its words are its text.
    let (spoken, text) = if author == "assistant" && clarp_core::text::carries_speech(&m.text) {
        clarp_core::text::reply_parts(&m.text, m.kind == "live")
    } else {
        (String::new(), text)
    };
    let receipt = if author == "user" { receipt_row(m) } else { None };
    // Another agent's message folds to one line until opened by its key
    // (a resolved decision is its receipt instead).
    let prompt = if author == "user" && receipt.is_none() { clarp_core::agent_prompt::of(m) } else { None };
    let prompt_open = prompt.as_ref().is_some_and(|p| prompt_open(expanded, &p.key));
    // The user's own words stay literal; replies and opened prompts are
    // Markdown. A resolved decision is its receipt, never the Host's prompt.
    let blocks = match &prompt {
        _ if receipt.is_some() => Vec::new(),
        // The card draws the sentence; the raw words wait in its Details.
        _ if author == "error" => Vec::new(),
        Some(_) if !prompt_open => Vec::new(),
        None if author == "user" => vec![clarp_engine::blocks::Block::Prose(text.clone())],
        _ => clarp_engine::blocks::blocks(&text),
    };
    let count = (row.activity_count as usize).max(row.tools.len()).max(row.display_cells.len());
    let has_activity = !row.activity && count > 0;
    let inline = always_show_tools || row.activity_inline;
    let label = if !has_activity || inline {
        String::new()
    } else if !row.group_label.is_empty() {
        row.group_label.clone()
    } else if !row.activity_label.is_empty() {
        row.activity_label.clone()
    } else {
        // i18n: chat, label of a group of tool calls in the transcript; {n} is how many
        clarp_core::tr!("{n} tool call" | "{n} tool calls" % count)
    };
    // A group is keyed by its first member (presentation `toggle_group`).
    let group_id = if row.group_label.is_empty() { String::new() } else { m.id.clone() };
    let open = has_activity && (inline || if group_id.is_empty() { expanded.contains(&m.id) } else { row.group_expanded });
    let literal = author == "user" && prompt.is_none();
    let raw_shown: Vec<crate::MessageBlock> = blocks.iter()
        .flat_map(|b| crate::artifacts_view::with_images(b, literal, session, image_host))
        .collect();
    let raw_block_count = raw_shown.len();
    let mut shown = coalesce_plain_prose(raw_shown);
    // Image blocks the keyboard reaches (J/K) and enlarges: not the
    // web's, which are never fetched.
    for (index, block) in shown.iter_mut().enumerate() {
        if block.kind == "images" && slint::Model::iter(&block.images).any(|i| !i.foreign) {
            block.key = crate::artifacts_view::image_key(&m.id, index).into();
        }
    }
    let has_rich_text = shown.iter().any(|b| matches!(b.kind.as_str(), "prose" | "heading" | "quote") && !b.plain);
    let can_open_panel = author == "assistant"
        && (raw_block_count > 1
            || text.len() > 280
            || shown.iter().any(|b| matches!(b.kind.as_str(), "code" | "table")));
    MessageRow {
        id: m.id.clone().into(),
        author: author.into(),
        spoken: spoken.into(),
        blocks: ModelRc::new(VecModel::from(shown)),
        has_rich_text,
        can_open_panel,
        stamp: message_stamp(&m.timestamp).into(),
        meta: SharedString::new(),
        pending: m.pending,
        // The pane decides once the grace period has passed.
        status_due: false,
        failed: m.delivery_failed,
        failure: m.delivery_error.as_str().into(),
        // A Stop withdrew this send before handoff (F4); never shown on a
        // send this client still has pending or failed.
        stopped: m.send_state == "stopped" && !m.pending && !m.delivery_failed,
        activity_label: label.into(),
        group_id: group_id.into(),
        expanded: open,
        tools: {
            let tools: Vec<ToolRow> = row.tools.iter().filter(|t| crate::cells_view::shows_tool(row, t)).map(tool_row).collect();
            if tools.is_empty() { ModelRc::default() } else { ModelRc::new(VecModel::from(tools)) }
        },
        cells: {
            let cells = crate::cells_view::cells(row);
            if cells.is_empty() { ModelRc::default() } else { ModelRc::new(VecModel::from(cells)) }
        },
        artifacts: ModelRc::default(),
        live: crate::LiveRow::default(),
        receipt: receipt.unwrap_or_default(),
        prompt: prompt.map_or_else(crate::PromptRow::default, |p| crate::PromptRow {
            initial: p.sender.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
            key: p.key.into(),
            sender: p.sender.into(),
            line: p.line.into(),
            expanded: prompt_open,
        }),
        // The pane fills in Show work (Conversation view, #702).
        work_key: SharedString::new(),
        work_open: false,
        // The pane puts the rows of opened work in one box (#727).
        work_box: SharedString::new(),
        // The pane fills in the count, the buttons and their state.
        error: m.turn_error.as_ref().map(crate::turn_error_view::card).unwrap_or_default(),
    }
}

/// The receipt a resolved-decision prompt shows as (its agent, kind and
/// whether its card is in the chat are the pane's to fill in).
pub(crate) fn receipt_row(m: &clarp_core::protocol::Message) -> Option<crate::ReceiptRow> {
    let receipt = clarp_core::decision_receipt::parse(&m.text)?;
    let kind = if matches!(receipt.outcome, clarp_core::decision_receipt::Outcome::Answered(_)) { "QUESTION" } else { "DECISION" };
    Some(crate::ReceiptRow {
        key: receipt_key(&m.id).into(),
        question: receipt.question.into(),
        mark: receipt.outcome.mark().into(),
        outcome: receipt.outcome.label().into(),
        tone: receipt.outcome.tone().into(),
        kind: kind.into(),
        agent: SharedString::new(),
        artifact_id: receipt.artifact_id.into(),
        linked: false,
    })
}

/// A receipt's key: J/K and link hints reach it by its message.
pub(crate) fn receipt_key(message_id: &str) -> String {
    format!("receipt:{message_id}")
}

/// What a cached row was built from: an equal source builds an equal row.
#[derive(PartialEq)]
struct RowSource {
    row: PresentedRow,
    always: bool,
    open: bool,
    /// Another agent's prompt is open (by its key).
    prompt_open: bool,
    /// Rows with images are built again when a picture lands.
    pictures: Option<u64>,
    /// The find bar's words marked in it.
    highlight: Option<Highlight>,
}

/// Each transcript row as `message_row` built it (Markdown blocks, styled
/// text, tools and cells), kept per message id while its presented source
/// is unchanged, so an update re-parses only the rows that changed: a
/// streamed reply's tick rebuilds one row, not the whole chat.
#[derive(Default)]
pub(crate) struct RowCache {
    rows: std::collections::HashMap<String, (RowSource, MessageRow)>,
    image_host: Option<String>,
    /// Live item rows (docs/live-items.md): key → the entry's signature
    /// (revision, status, revealed text, …) and the row built from it.
    live: std::collections::HashMap<String, (String, MessageRow)>,
    /// Rows built (not reused) so far.
    pub(crate) built: u64,
}

impl RowCache {
    pub(crate) fn clear(&mut self) {
        self.rows.clear();
        self.live.clear();
    }

    /// A live item's row, built again only when its signature changed (a
    /// streaming message's blocks then come from the committed-block cache,
    /// so only its tail is parsed).
    pub(crate) fn live_row(&mut self, entry: &clarp_core::live_present::Entry) -> MessageRow {
        let signature = crate::live_view::signature(entry);
        if let Some((seen, row)) = self.live.get(&entry.key)
            && *seen == signature
        {
            return row.clone();
        }
        self.built += 1;
        let row = crate::live_view::row(entry, crate::live_view::cached_blocks(entry));
        self.live.insert(entry.key.clone(), (signature, row.clone()));
        row
    }

    /// Drops live rows no longer shown.
    pub(crate) fn keep_live(&mut self, keys: &std::collections::HashSet<&str>) {
        self.live.retain(|key, _| keys.contains(key.as_str()));
    }

    /// `highlight`: the find bar's words, marked in the rows in its set.
    pub(crate) fn rows(
        &mut self,
        presented: &[PresentedRow],
        always: bool,
        expanded: &std::collections::HashSet<String>,
        session: &str,
        image_host: Option<&str>,
        highlight: Option<(&Highlight, &std::collections::HashSet<String>)>,
    ) -> Vec<MessageRow> {
        if self.image_host.as_deref() != image_host {
            self.rows.clear();
            self.image_host = image_host.map(str::to_owned);
        }
        let pictures = crate::artifacts_view::pictures_landed();
        let mut kept = std::collections::HashMap::with_capacity(presented.len());
        let rows = presented
            .iter()
            .map(|row| {
                let id_str = row.message.id.as_str();
                let open = expanded.contains(id_str);
                let prompt_open = row.message.origin == "agent" && prompt_open(expanded, &clarp_core::agent_prompt::key(id_str));
                let marked = highlight.filter(|(_, ids)| ids.contains(id_str)).map(|(h, _)| h);
                let reused = self.rows.remove_entry(id_str).filter(|(_, (source, _))| {
                    source.always == always
                        && source.open == open
                        && source.prompt_open == prompt_open
                        && source.pictures.is_none_or(|p| p == pictures)
                        && source.highlight.as_ref() == marked
                        && source.row == *row
                });
                let (id, (source, shown)) = reused.unwrap_or_else(|| {
                    self.built += 1;
                    let shown = with_highlight(marked, || message_row(row, always, expanded, session, image_host));
                    let images = slint::Model::iter(&shown.blocks).any(|b| b.kind == "images");
                    (
                        id_str.to_owned(),
                        (RowSource { row: row.clone(), always, open, prompt_open, pictures: images.then_some(pictures), highlight: marked.cloned() }, shown),
                    )
                });
                let copy = shown.clone();
                kept.insert(id, (source, shown));
                copy
            })
            .collect();
        self.rows = kept;
        rows
    }
}
