use super::*;

pub(super) struct WindowResult {
    pub read_until: u64,
    pub wrote: bool,
    pub committed: clarp_kernel::journal::Committed,
    pub revealed_at: Option<i64>,
    pub already_refused: bool,
    pub aloud: Vec<Spoken>,
    pub shown: Vec<String>,
    pub cut_short_candidate: Option<(Origin, bool, bool, Vec<u64>)>,
    pub stopped_at: Option<u64>,
    pub damaged_offsets: Vec<u64>,
}

impl Actor {
    pub(super) fn finish_window(
        &mut self,
        turn: TurnId,
        res: WindowResult,
        reading: Reading,
        out: &mut Outputs,
        now_ms: i64,
    ) -> Result<bool, ActorError> {
        if let Some(at) = res.revealed_at {
            let events = self
                .shown
                .set_turn_audience(clarp_kernel::coordination::USER, at);
            self.shown_events.extend(events);
        }
        if !res.already_refused && self.recorder.agent().refused_live_binding() {
            clarp_backend::past::report_refused_session(self.backend.id());
        }
        let (over, lingers) = {
            let Some(live) = self.live.as_mut() else {
                return Ok(false);
            };
            live.offset = res.read_until;
            for line in &res.aloud {
                self.speech.apply(line);
                out.changed.speech = true;
            }
            if res.wrote {
                self.unstored_changes = 0;
                out.changed.conversation = true;
                out.changed.status |= !res.committed.events.is_empty();
            }
            if !res.shown.is_empty() {
                let base = self.recorder.last_seq() * REVISION_STEP;
                for draft in &mut live.drafts {
                    if res.shown.contains(&draft.id) {
                        self.unstored_changes += 1;
                        draft.revision = base + self.unstored_changes.min(REVISION_STEP - 1);
                        self.shown_revision = draft.revision;
                        out.changed.conversation = true;
                    }
                }
            }
            (live.over, live.ended_at.is_some())
        };
        self.say_owed_compaction()?;
        if lingers {
            self.linger(now_ms);
        } else if over && self.recorder.agent().live().map(Turn::id) != Some(turn) {
            self.forget_live();
        }
        if let Some((origin, was_stopping, was_stopped_by_shim, seqs)) = res.cut_short_candidate
            && let Some(note) = self.maybe_cut_short_note(
                turn,
                &origin,
                was_stopping,
                was_stopped_by_shim,
                &seqs,
            )?
        {
            out.cut_short = Some(note);
        }
        if reading == Reading::Window {
            self.step_owes = Some(res.committed.effects);
        } else {
            self.carry_out(res.committed.effects, out, now_ms)?;
        }
        if std::mem::take(&mut self.stopped_for_pool)
            && let Some(pool) = &self.pool
        {
            pool.stopped(now_ms);
        }
        if let Some(until) = res.stopped_at {
            let again = res.damaged_offsets.iter().filter(|offset| **offset >= until);
            out.damaged_lines = out.damaged_lines.saturating_sub(again.count());
            out.passed.push(self.status());
        }
        Ok(reading == Reading::Window)
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn apply_reply_signal(
    live: &mut LiveTurn,
    shown: &mut clarp_kernel::live::Hub,
    shown_events: &mut Vec<serde_json::Value>,
    has_teams: bool,
    batch: &mut Batch<'_>,
    turn: TurnId,
    mut reply: clarp_kernel::conversation::Reply,
    aloud: &mut Vec<Spoken>,
    t: i64,
) -> Result<Entry, ActorError> {
    live.drafts.retain(|draft| draft.id != reply.id);
    reply.trace_id = live.trace_id.clone();
    reply.origin = live.origin.clone();
    reply.backend_session = batch.agent().backend_session().map(str::to_owned);
    let speak = if let Some(separate) = &live.steering.separate {
        reply.turn = separate.turn.0;
        reply.trace_id.clone_from(&separate.message.trace_id);
        reply.origin = separate.reply_origin();
        separate.message.speak
    } else {
        live.speak
    };
    let (text, idle) = kept_words(std::mem::take(&mut reply.text), &reply.origin);
    reply.text = text;
    if idle && has_teams {
        teams::record_noop(batch, &reply.id, t)?;
    }
    if has_teams {
        teams::capture(batch, &reply, t)?;
    }
    let followed = live.said.reply(
        &reply.id,
        !reply.text.trim().is_empty(),
        !reply.tools.is_empty(),
        Some(Shown {
            hub: shown,
            now: t,
            events: shown_events,
        }),
    );
    follow(batch, followed, turn, t)?;
    if speak {
        let trace = reply.trace_id.as_deref();
        let speech = live.interpreter.speech_text(&reply.text);
        for line in lines_of(&reply.id, reply.turn, &speech, trace, t) {
            batch.item(record_item(kind::LINE, line.id.clone(), &line, t)?);
            aloud.push(line);
        }
    }
    Ok(Entry::Reply(reply))
}

pub(super) fn apply_tool_signal(
    live: &mut LiveTurn,
    batch: &mut Batch<'_>,
    turn: TurnId,
    mut call: ToolCall,
    t: i64,
) -> Result<Entry, ActorError> {
    call.origin = live.origin.clone();
    call.trace_id = live.trace_id.clone();
    if let Some(separate) = &live.steering.separate {
        call.turn = separate.turn.0;
        call.trace_id.clone_from(&separate.message.trace_id);
        call.origin = separate.reply_origin();
    }
    let known = live.tools.iter().any(|tool| tool.id == call.id);
    if call.reply.is_none() && (call.status == ToolStatus::Running || !known) {
        follow(batch, live.said.work(), turn, t)?;
    }
    if !live.counted.contains(&call.id) {
        live.counted.insert(call.id.clone());
        live.tool_count = live.tool_count.saturating_add(1);
        if call.status != ToolStatus::Running {
            live.came_done = live.came_done.saturating_add(1);
        }
    }
    follow_tool(&mut live.tools, &mut live.calls, &call);
    Ok(Entry::Tool(call))
}
