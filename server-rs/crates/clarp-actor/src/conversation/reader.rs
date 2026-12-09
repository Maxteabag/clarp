//! Assembling current versioned conversation rows from append-only log items.

use std::collections::HashMap;

use clarp_kernel::conversation::{Commentary, Entry, TurnEnd};
use clarp_kernel::journal::kind;
use clarp_ports::log::{AgentLog, Item, Seq};

use crate::{ActorError, helper_cells};
use super::anchors::{Anchor, AnchorCache, TurnAnchors, find_anchors, read_into_turn};
use super::imported_anchors::ImportedAnchors;
use super::paging::Span;
use super::resend;
use super::split::{TurnAudience, mixed_record, original_mark, recorded_end, restamp_key, split_marks};
use super::{
    CHUNK, Draft, Place, REVISION_STEP, ReadInto, Versioned, Which, conversation_in, corrupt,
    given_by_an_agent,
};

/// Reads rows as they are now: each with the parts that name it.
pub(super) struct Reader<'a> {
    pub(super) log: &'a dyn AgentLog,
    imported_anchors: Option<&'a ImportedAnchors>,
    /// The actor's walks of its newest turns, so a read of a running turn reads what is new.
    anchor_cache: Option<&'a AnchorCache>,
    /// It reads a helper's chat ([`in_conversation_view`]).
    helper: bool,
    /// How the turns asked about ended, and where in the log that is said.
    ends: HashMap<u64, Option<(TurnEnd, Seq)>>,
    anchors: HashMap<u64, TurnAnchors>,
    /// Whether the turns asked about answer another agent ([`mark_of`]).
    marks: HashMap<u64, TurnAudience>,
}

impl<'a> Reader<'a> {
    pub(super) fn new(log: &'a dyn AgentLog) -> Self {
        Self {
            log,
            imported_anchors: None,
            anchor_cache: None,
            helper: false,
            ends: HashMap::new(),
            anchors: HashMap::new(),
            marks: HashMap::new(),
        }
    }

    /// For this reader of the conversation: a helper's chat counts the turns other agents give
    /// it as its conversation.
    pub(super) fn reading(mut self, which: Which) -> Self {
        self.helper = which.is_helper_chat();
        self
    }

    pub(super) fn with_span(mut self, span: Span<'a>) -> Self {
        self.imported_anchors = span.imported_anchors;
        self.anchor_cache = span.anchor_cache;
        self
    }

    /// Read the turn's durable audience boundary once per page.
    fn mark(&mut self, turn: u64) -> Result<&TurnAudience, ActorError> {
        if let std::collections::hash_map::Entry::Vacant(slot) = self.marks.entry(turn) {
            let marker = mixed_record(self.log, turn)?;
            let audience = match marker {
                Some(marker) if marker.body.is_empty() => TurnAudience::User { restamped: true },
                marker => match original_mark(self.log, turn)? {
                    Some(sender) => {
                        let split = marker
                            .as_ref()
                            .map(|item| {
                                serde_json::from_slice(&item.body)
                                    .map(|split| (item.seq, split))
                                    .map_err(|error| corrupt(item, error))
                            })
                            .transpose()?;
                        let marks = match &split {
                            Some((at, _)) => split_marks(self.log, turn, *at)?,
                            None => Vec::new(),
                        };
                        TurnAudience::Agents {
                            sender,
                            split,
                            marks,
                        }
                    }
                    None => TurnAudience::User { restamped: false },
                },
            };
            slot.insert(audience);
        }
        Ok(&self.marks[&turn])
    }

    pub(super) fn draft_mark(&mut self, draft: &Draft) -> Result<Option<String>, ActorError> {
        Ok(self
            .mark(draft.turn)?
            .sender(&draft.id, Seq::MAX, true)
            .map(str::to_owned))
    }

    /// How this turn ended, when it has.
    pub(super) fn end(&mut self, turn: u64) -> Result<Option<&(TurnEnd, Seq)>, ActorError> {
        if !self.ends.contains_key(&turn) {
            self.ends.insert(turn, recorded_end(self.log, turn)?);
        }
        Ok(self.ends.get(&turn).and_then(Option::as_ref))
    }

    /// The anchors of this turn, as far as it has got. A turn a follow-up replaced has none.
    fn anchors(&mut self, turn: u64) -> Result<&TurnAnchors, ActorError> {
        if !self.anchors.contains_key(&turn) {
            let anchors = match self.end(turn)? {
                Some((end, _)) if end.status == "replaced" => TurnAnchors::default(),
                end => {
                    let end = end.map(|(_, seq)| *seq);
                    match self.anchor_cache {
                        Some(cache) => cache.anchors(self.log, turn, end, self.helper)?,
                        None => find_anchors(self.log, turn, end, self.helper)?,
                    }
                }
            };
            self.anchors.insert(turn, anchors);
        }
        Ok(&self.anchors[&turn])
    }

    /// The turn's id as the live view names it, from the message it began for: written at
    /// its start, so the same for good, also once a newer message's turn replaced it and it
    /// has no anchors (a row's content changes only with its revision).
    fn turn_id(&mut self, turn: u64) -> Result<Option<String>, ActorError> {
        if let Some(id) = &self.anchors(turn)?.turn_id {
            return Ok(Some(id.clone()));
        }
        let end = self.end(turn)?.map(|(_, seq)| *seq);
        Ok(find_anchors(self.log, turn, end, self.helper)?.turn_id)
    }

    /// The anchor with this id, when the row is one of its turn's.
    fn anchor_of(&mut self, turn: u64, id: &str) -> Result<Option<&Anchor>, ActorError> {
        Ok(self.anchors(turn)?.of(id))
    }

    /// The reply this row decided was an answer, which entered the conversation view with it:
    /// a reply with words after it, or a message of the user's read into its turn.
    fn decided_by(&mut self, item: &Item, entry: &Entry) -> Result<Option<String>, ActorError> {
        let turn = match entry {
            Entry::Reply(reply) => Some(item.turn.unwrap_or(reply.turn)),
            Entry::Message(_) => read_into_turn(self.log, item)?.map(|(turn, _)| turn),
            _ => None,
        };
        Ok(match turn {
            Some(turn) => self.anchors(turn)?.decides.get(entry.id()).cloned(),
            None => None,
        })
    }

    /// The anchor the turn's end settled, once it has ended.
    fn settled_anchor(&mut self, turn: u64) -> Result<Option<&Anchor>, ActorError> {
        Ok(self.anchors(turn)?.settled())
    }

    fn chat_row(&mut self, row: &mut Versioned, which: Which) -> Result<(), ActorError> {
        if matches!(which, Which::Chat { .. })
            && let Entry::Imported(imported) = &row.entry
        {
            row.session_rows = self.imported_count(imported)?;
        }
        let ended = match row.turn_number {
            Some(turn) if matches!(which, Which::Chat { .. }) => Some(self.end(turn)?.is_some()),
            _ => None,
        };
        // Before its turn ends, only a reply can be an answer. A message read into a turn is of
        // a turn that never ends by itself, and is conversation without an anchor.
        if let (Some(turn), Some(ended)) = (row.turn_number, ended)
            && (ended || matches!(row.entry, Entry::Reply(_)))
        {
            // An anchor changed where it entered the conversation view: the row or the end
            // that decided it.
            match self.anchors(turn)?.of(row.entry.id()) {
                Some(anchor) => {
                    row.session_rows = Some(anchor.session_rows);
                    row.revision = row.revision.max(anchor.entered * REVISION_STEP);
                    // The answer of its turn is said at the end, also where work came after it
                    // (a turn stopped as its tool ran): as those who watched the turn were shown
                    // it, and as the conversation view holds it (issue 801).
                    row.commentary = false;
                }
                // Words of a running turn that nothing has decided yet are no answer: those
                // who watch the turn are shown them as commentary until the turn decides
                // (issue 771), and a chat read in the middle of the turn says the same (issue
                // 858). Whatever decides them later (the next words, a message read into the
                // turn, work, or the turn's end) is newer than the row, so its revision rises
                // with the change.
                None if !ended && !row.live => row.commentary = true,
                None => {}
            }
        }
        // A goal's check-in that was sent again for the apps (`resend`) is, in a chat, as new
        // as that. To a reader of everything it is where it was written.
        if matches!(which, Which::Chat { .. })
            && clarp_kernel::turn::names_a_goal_wake(row.entry.id())
            && let Some(resent) = self.log.find(&resend::key(row.entry.id()))?
            && resent.kind == kind::RESENT_ROW
        {
            row.revision = row.revision.max(resent.seq * REVISION_STEP);
        }
        Ok(())
    }

    fn imported_count(
        &self,
        imported: &clarp_kernel::conversation::Imported,
    ) -> Result<Option<usize>, ActorError> {
        match self.imported_anchors {
            Some(anchors) => anchors.count(self.log, imported),
            None => Ok(None),
        }
    }

    pub(super) fn hidden(&mut self, item: &Item, entry: &Entry) -> Result<Option<String>, ActorError> {
        if matches!(entry, Entry::Note(_)) {
            return Ok(None);
        }
        // An imported row carries its audience from its source Host, outside this
        // agent's turn journal.
        if let Entry::Imported(imported) = entry {
            if imported.row["kind"] == clarp_kernel::coordination::NOTE_KIND {
                return Ok(None);
            }
            if imported.row["audience"] == clarp_kernel::coordination::AGENTS {
                let sender = ["sender_agent_id", "reply_to_agent_id"]
                    .iter()
                    .filter_map(|field| imported.row[*field].as_str())
                    .find(|id| !id.is_empty())
                    .unwrap_or_default();
                return Ok(Some(sender.to_owned()));
            }
        }
        match item.turn.or(entry.turn()) {
            Some(turn) => Ok(self
                .mark(turn)?
                .sender(entry.id(), item.seq, matches!(entry, Entry::Reply(_)))
                .map(str::to_owned)),
            None => Ok(None),
        }
    }

    fn allows(&mut self, item: &Item, entry: &Entry, which: Which) -> Result<bool, ActorError> {
        if !which.keeps(entry) || (which.hides() && self.hidden(item, entry)?.is_some()) {
            return Ok(false);
        }
        let Some(respect_audience) = which.conversation_only() else {
            return Ok(true);
        };
        let helper = which.is_helper_chat();
        if respect_audience
            && !(helper && given_by_an_agent(entry))
            && (self.hidden(item, entry)?.is_some()
                || matches!(entry, Entry::Imported(import) if import.row["audience"] == "agents"))
        {
            return Ok(false);
        }
        if conversation_in(entry, None, helper) {
            return Ok(true);
        }
        if let Entry::Imported(imported) = entry {
            return Ok(self.imported_count(imported)?.is_some());
        }
        Ok(match item.turn.or(entry.turn()) {
            Some(turn) => self.anchor_of(turn, entry.id())?.is_some(),
            None => false,
        })
    }

    pub(super) fn keeps_item(&mut self, item: &Item, which: Which) -> Result<bool, ActorError> {
        if which == Which::All {
            return Ok(true);
        }
        let entry = Entry::from_item(item).map_err(|why| corrupt(item, why))?;
        if which.conversation_only().is_some()
            && let Some(Entry::TurnEnd(end)) = &entry
            && let Some(anchor) = self.settled_anchor(end.turn)?
        {
            let id = anchor.id.clone();
            if self.stored(&id, which)?.is_some() {
                return Ok(true);
            }
        }
        // A row that brought an earlier reply into the conversation view brings it to a reader
        // of that view, even when the row itself is not in it.
        if which.conversation_only().is_some()
            && let Some(entry) = &entry
            && let Some(id) = self.decided_by(item, entry)?
            && self.stored(&id, which)?.is_some()
        {
            return Ok(true);
        }
        if entry
            .as_ref()
            .and_then(Entry::part_of)
            .is_some_and(|id| which.skips_form_answer(id))
        {
            return Ok(false);
        }
        if which.hides() || which.conversation_only().is_some() {
            let parent = helper_cells::parent(item)?;
            if let Some(id) = parent
                .as_deref()
                .or_else(|| entry.as_ref().and_then(Entry::part_of))
            {
                if let Some(row) = self.log.find(id)?
                    && let Some(entry) = Entry::from_item(&row).map_err(|why| corrupt(&row, why))?
                {
                    return self.allows(&row, &entry, which);
                }
                return Ok(false);
            }
        }
        entry
            .as_ref()
            .map_or(Ok(true), |entry| self.allows(item, entry, which))
    }

    /// The row this item is, as it is now.
    fn row(&mut self, item: &Item, entry: Entry) -> Result<Versioned, ActorError> {
        let mut row = Versioned {
            turn_number: item.turn.or(entry.turn()),
            ..Versioned::of(entry, item.seq * REVISION_STEP, item.ts_ms)
        };
        let mut newest = item.seq;
        row.coordination = self.hidden(item, &row.entry)?;
        // A message read into another turn names that turn: written with the read, so it is
        // there from the row's first revision on.
        if matches!(row.entry, Entry::Message(_))
            && let Some((into, at)) = read_into_turn(self.log, item)?
        {
            row.read_into = self.turn_id(into)?.map(|trace_id| ReadInto {
                trace_id,
                turn: into,
                at,
            });
        }
        let split = if let Some(turn) = row.turn_number {
            let audience = self.mark(turn)?;
            if matches!(audience, TurnAudience::User { restamped: true })
                && let Some(restamp) = self.log.find(&restamp_key(row.entry.id()))?
                && restamp.kind == kind::AUDIENCE_ROW
            {
                newest = newest.max(restamp.seq);
            }
            matches!(
                self.mark(turn)?,
                TurnAudience::Agents { split: Some(_), .. }
            )
        } else {
            false
        };
        if let Entry::Imported(import) = &mut row.entry
            && import.row["display_cells"]
                .as_array()
                .is_some_and(|cells| cells.iter().any(|c| c["ephemeral"] == true))
            && let Some((seq, cells)) =
                helper_cells::current(self.log, &import.id, item.seq)?
        {
            import.row["display_cells"] = cells;
            newest = newest.max(seq);
        }
        if let Entry::Tool(call) = &mut row.entry
            && call
                .cell
                .as_ref()
                .is_some_and(|cell| cell["ephemeral"] == true)
            && let Some((seq, cell)) = helper_cells::current(self.log, &call.id, item.seq)?
        {
            call.cell = Some(cell);
            newest = newest.max(seq);
        }
        if let Entry::Reply(reply) = &row.entry {
            for id in &reply.tools {
                let Some(stored) = self.log.find(id)? else {
                    continue; // told of and never written: the turn was cut off there
                };
                if let Some(Entry::Tool(mut call)) =
                    Entry::from_item(&stored).map_err(|error| corrupt(&stored, error))?
                {
                    if split
                        && row.coordination.is_none()
                        && self
                            .mark(call.turn)?
                            .sender(id, stored.seq, false)
                            .is_some()
                    {
                        continue;
                    }
                    newest = newest.max(stored.seq);
                    if call
                        .cell
                        .as_ref()
                        .is_some_and(|cell| cell["ephemeral"] == true)
                        && let Some((seq, cell)) =
                            helper_cells::current(self.log, &call.id, stored.seq)?
                    {
                        call.cell = Some(cell);
                        newest = newest.max(seq);
                    }
                    row.tools.push(call);
                }
            }
            if !reply.text.trim().is_empty()
                && let Some(stored) = self.log.find(&Commentary::id_of(&reply.id))?
            {
                newest = newest.max(stored.seq);
                row.commentary = true;
            }
        }
        if let Some(turn) = row.turn_number
            && let Some((end, seq)) = self.end(turn)?
            && end.closes == row.entry.id()
        {
            newest = newest.max(*seq);
            row.turn = Some(end.clone());
        }
        row.revision = newest * REVISION_STEP;
        Ok(row)
    }

    /// The row with this id as it is now, when this reader gets it. `None` for what is no
    /// row: a part of one, a message that still waits outside the conversation.
    pub(super) fn stored(&mut self, id: &str, which: Which) -> Result<Option<Versioned>, ActorError> {
        let Some(stored) = self.log.find(id)? else {
            return Ok(None);
        };
        if !kind::ROWS.has(stored.kind) {
            return Ok(None);
        }
        let entry = Entry::from_item(&stored).map_err(|error| corrupt(&stored, error))?;
        if let Some(entry) = entry
            && self.allows(&stored, &entry, which)?
        {
            let mut row = self.row(&stored, entry)?;
            self.chat_row(&mut row, which)?;
            return Ok(Some(row));
        }
        Ok(None)
    }
}

/// The rows these items are about, each once and as it is now. The items are oldest first.
/// An item that is a row puts it where it stands. An item that is a part of a row says that
/// the row changed: among changes ([`Place::Newest`]) the row stands where its newest part
/// is; in a chat ([`Place::First`]) it stays where it is, and a part of a row that is not on
/// the page says nothing.
pub(super) fn rows(
    log: &dyn AgentLog,
    items: &[Item],
    place: Place,
    which: Which,
    span: Span<'_>,
) -> Result<Vec<Versioned>, ActorError> {
    let mut reader = Reader::new(log).with_span(span).reading(which);
    rows_with(&mut reader, items, place, which)
}

pub(super) fn rows_with(
    reader: &mut Reader<'_>,
    items: &[Item],
    place: Place,
    which: Which,
) -> Result<Vec<Versioned>, ActorError> {
    enum Slot {
        Row(Box<Versioned>),
        Refresh(String),
    }

    let mut slots: Vec<Option<Slot>> = Vec::with_capacity(items.len());
    let mut by_id: HashMap<String, usize> = HashMap::with_capacity(items.len());

    let schedule_refresh =
        |id: String, slots: &mut Vec<Option<Slot>>, by_id: &mut HashMap<String, usize>| {
            let pos = slots.len();
            if let Some(old) = by_id.insert(id.clone(), pos) {
                slots[old] = None;
            }
            slots.push(Some(Slot::Refresh(id)));
        };

    for item in items {
        // A row named again: it is given again, as it is now. A hidden row the user joined is
        // news to every reader; a check-in sent again for the apps (`resend`) only to a chat,
        // not to the goal keeper or a delegate's start. A sending again that names no row
        // only marks that a pass of them was made.
        if item.kind == kind::AUDIENCE_ROW || item.kind == kind::RESENT_ROW {
            let id = String::from_utf8_lossy(&item.body);
            let news = item.kind == kind::AUDIENCE_ROW || matches!(which, Which::Chat { .. });
            if place == Place::Newest && news && !id.is_empty() {
                schedule_refresh(id.into_owned(), &mut slots, &mut by_id);
            }
            continue;
        }
        if let Some(id) = helper_cells::parent(item)? {
            if place == Place::Newest {
                schedule_refresh(id, &mut slots, &mut by_id);
            }
            continue;
        }
        let Some(entry) = Entry::from_item(item).map_err(|error| corrupt(item, error))? else {
            continue;
        };
        if place == Place::Newest
            && matches!(which, Which::Chat { .. })
            && let Entry::TurnEnd(end) = &entry
            && let Some(anchor) = reader.settled_anchor(end.turn)?
            && anchor.id != end.closes
        {
            schedule_refresh(anchor.id.clone(), &mut slots, &mut by_id);
        }
        if let Some(changed) = entry.part_of() {
            if place == Place::Newest {
                schedule_refresh(changed.to_owned(), &mut slots, &mut by_id);
            }
            continue;
        }
        // A row that decided an earlier reply was an answer: that reply entered the
        // conversation view with it, and changed.
        if place == Place::Newest
            && matches!(which, Which::Chat { .. })
            && let Some(earlier) = reader.decided_by(item, &entry)?
        {
            schedule_refresh(earlier, &mut slots, &mut by_id);
        }
        if !reader.allows(item, &entry, which)? {
            continue;
        }
        let mut row = reader.row(item, entry)?;
        reader.chat_row(&mut row, which)?;
        let id = row.entry.id().to_owned();
        match by_id.get(&id).copied() {
            // A call that is a row by itself was written again when it ended. In a chat it
            // keeps the place and the time of its first appearance.
            Some(at) if place == Place::First => {
                if let Some(Some(Slot::Row(existing))) = slots.get_mut(at) {
                    let ts_ms = existing.ts_ms;
                    **existing = Versioned { ts_ms, ..row };
                }
            }
            Some(old) => {
                slots[old] = None;
                by_id.insert(id, slots.len());
                slots.push(Some(Slot::Row(Box::new(row))));
            }
            None => {
                by_id.insert(id, slots.len());
                slots.push(Some(Slot::Row(Box::new(row))));
            }
        }
    }

    let mut found = Vec::with_capacity(by_id.len());
    for slot in slots.into_iter().flatten() {
        match slot {
            Slot::Row(row) => found.push(*row),
            Slot::Refresh(id) => found.extend(reader.stored(&id, which)?),
        }
    }
    Ok(found)
}

/// The chat-list preview of a hiding chat and its preview without unfinished drafts.
pub(crate) fn visible_previews(
    log: &dyn AgentLog,
    drafts: &[Draft],
    candidate: impl Fn(&Entry) -> bool,
    limit: usize,
) -> Result<(Option<Versioned>, Option<Versioned>), ActorError> {
    let mut reader = Reader::new(log);
    let mut head = None;
    let mut head_left = limit;
    for draft in drafts.iter().rev() {
        let row = draft.versioned();
        if head_left > 0 && candidate(&row.entry) {
            head_left -= 1;
            if reader.draft_mark(draft)?.is_none() {
                head = Some(row);
                break;
            }
        }
    }

    let mut cursor = Seq::MAX;
    let mut completed_left = limit;
    let mut chunk = 8usize;
    while completed_left > 0 {
        let items = log.read_before(cursor, kind::ROWS, chunk)?;
        let end = items.len() < chunk;
        for item in items.into_iter().rev() {
            cursor = item.seq;
            let Some(entry) = Entry::from_item(&item).map_err(|why| corrupt(&item, why))? else {
                continue;
            };
            if !candidate(&entry) {
                continue;
            }
            let hidden = reader.hidden(&item, &entry)?.is_some();
            if !hidden {
                let completed = reader.row(&item, entry)?;
                if head.is_none() && head_left > 0 {
                    head = Some(completed.clone());
                }
                return Ok((head, Some(completed)));
            }
            head_left = head_left.saturating_sub(1);
            completed_left -= 1;
            if completed_left == 0 {
                break;
            }
        }
        if end {
            break;
        }
        chunk = (chunk * 2).min(CHUNK);
    }
    Ok((head, None))
}

/// The row with this id as it is now, with its turn's end if it closed one.
pub(crate) fn one(log: &dyn AgentLog, id: &str) -> Result<Option<Versioned>, ActorError> {
    Reader::new(log).stored(id, Which::All)
}
