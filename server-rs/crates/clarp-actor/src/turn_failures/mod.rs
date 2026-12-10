//! Turn failure handling, closing records, and outside-spool termination.

use super::*;

/// What the Host says in a conversation when a turn did not finish, so that whoever reads it
/// knows why there is no answer. A turn that was stopped on purpose needs no telling.
pub(super) fn ending_notice(
    turn: TurnId,
    name: &str,
    code: &str,
    reason: &str,
    trace_id: Option<String>,
) -> Entry {
    Entry::Notice(Notice {
        id: format!("n-{name}-{code}"),
        turn: Some(turn.0),
        code: code.to_string(),
        text: clarp_kernel::conversation::interrupted_sentence(reason),
        trace_id,
        kind: None,
    })
}

/// What a turn that failed leaves in the conversation.
pub(super) struct Failure<'a> {
    pub(super) turn: TurnId,
    /// The message the turn answered: the row goes under it, and is named after it.
    pub(super) message_id: &'a str,
    pub(super) origin: &'a Origin,
    /// What kind of failure it was (`failures`), and the tool's words for it.
    pub(super) kind: &'a str,
    pub(super) reason: &'a str,
    pub(super) model: &'a str,
    pub(super) trace_id: Option<String>,
    /// When the account has usage again, where the tool said so: the row says when.
    pub(super) resets: Option<failures::Resets>,
}

/// The row that says, under the message that caused it, why its turn failed: the sentence for
/// that kind of failure, and below it the provider's own words (`failures::told`). `None` for a
/// turn nobody was waiting for, and for one that was ended on purpose: the agent's state says
/// it, the conversation does not.
///
/// Whether the row closes the turn is the Python Host's rule, as both recordings of run
/// 43741530173 show it: a turn that put something into the conversation is closed by this
/// row, below what it said; a turn that said nothing is closed by its message, and this row
/// stands below the turn's end ([`closed_by_marker`]).
/// What a refused launch is called, as one refusal is told from another (R121): the launcher
/// could not start the shim, or the shim could not start the tool. Neither gave the tool
/// anything.
pub(super) const NO_SHIM: &str = "LaunchFailed";
pub(super) const NO_TOOL: &str = "SpawnFailed";

/// What follows a launch of the live turn that was refused before its tool was given anything.
pub(super) enum AfterRefusal {
    /// The turn waits, and is tried again then.
    Wait { until_ms: i64 },
    /// The turn ends failed, and its sender is told so in these words.
    End { notice: String },
}

/// The Python Host's rule for a launch it refused before anything was sent (R121,
/// `recovery_backoff`): a send's own try (the first attempt of a turn that started when it was
/// sent) is tried again a second later; every refusal from there on is counted, and the turn
/// waits as [`launch_refused::Refusals`] says, or ends at the eighth of one refusal. `refused`
/// is the live turn's count, begun anew for another turn. R193 counts queued handoff failures
/// from the journal, including the one about to be recorded.
pub(super) fn after_refusal(
    refused: &mut Option<(TurnId, launch_refused::Refusals)>,
    agent: &clarp_kernel::agent::Agent,
    turn: TurnId,
    kind: &str,
    reason: &str,
    now_ms: i64,
) -> AfterRefusal {
    if let Some(failures) = agent.handoff_launch_failures() {
        let failures = failures.saturating_add(1);
        return match launch_refused::after_handoff_failure(failures) {
            launch_refused::Next::Wait { ms } => AfterRefusal::Wait {
                until_ms: now_ms.saturating_add(ms),
            },
            launch_refused::Next::End => AfterRefusal::End {
                notice: handoff_notice(failures, reason, kind),
            },
        };
    }
    let own = matches!(agent.live(), Some(Turn::Starting(start))
        if start.id == turn && start.attempt == 1 && start.started_at_ms == start.accepted_at_ms);
    if own || refused.as_ref().is_none_or(|(counted, _)| *counted != turn) {
        *refused = Some((turn, launch_refused::Refusals::default()));
    }
    if own {
        return AfterRefusal::Wait {
            until_ms: now_ms.saturating_add(launch_refused::FIRST_WAIT_MS),
        };
    }
    let refusals = &mut refused
        .get_or_insert_with(|| (turn, launch_refused::Refusals::default()))
        .1;
    match refusals.failed(kind, reason) {
        launch_refused::Next::Wait { ms } => AfterRefusal::Wait {
            until_ms: now_ms.saturating_add(ms),
        },
        launch_refused::Next::End => AfterRefusal::End {
            notice: launch_refused::notice(refusals.failures, &refusals.error),
        },
    }
}

pub(super) fn handoff_notice(failures: u32, reason: &str, fallback: &str) -> String {
    let reason = if reason.is_empty() { fallback } else { reason };
    let brief = reason.chars().take(200).collect::<String>();
    launch_refused::notice(failures, &brief)
}

/// The row that tells the sender a message was never run (R121): where the turn's failure is
/// told, in the Python Host's words.
pub(super) fn never_run(turn: TurnId, message_id: &str, text: String, trace_id: Option<String>) -> Entry {
    Entry::Notice(Notice {
        id: format!("marker-{message_id}"),
        turn: Some(turn.0),
        code: Notice::TURN_FAILED.to_string(),
        text,
        trace_id,
        kind: None,
    })
}

pub(super) fn failure_marker(failed: Failure<'_>) -> Option<Entry> {
    if failed.kind == failures::INTERRUPTED || silent_when_failed(failed.origin.name()) {
        return None;
    }
    let told = failures::told(
        failed.kind,
        failed.reason,
        failed.model,
        failures::Known {
            resets: failed.resets,
            ..failures::Known::default()
        },
    );
    Some(Entry::Notice(Notice {
        id: format!("marker-{}", failed.message_id),
        turn: Some(failed.turn.0),
        code: Notice::TURN_FAILED.to_string(),
        text: told.row,
        trace_id: failed.trace_id,
        kind: (!failed.kind.is_empty()).then(|| failed.kind.to_owned()),
    }))
}

/// When the account a turn waits on has usage again, and when its wait began: what the time
/// is told against.
pub(super) fn resets_of(parked: &Parked) -> Option<failures::Resets> {
    parked.wait.resets_at_ms().map(|at_ms| failures::Resets {
        at_ms,
        said_at_ms: parked.since_ms,
    })
}

/// Whether the row that says why a turn failed closes the turn: it does when the turn put
/// something into the conversation before it failed, and `last_row` is no longer its message.
pub(super) fn closed_by_marker(last_row: &str, message_id: &str) -> bool {
    last_row != message_id
}

/// The name of one attempt of a turn: the turn's own for its first, and from the second on
/// the attempt's number with it, so that what two attempts write is never under one name.
pub(super) fn attempt_of(name: &str, attempt: u32) -> String {
    if attempt <= 1 {
        name.to_string()
    } else {
        format!("{name}.{attempt}")
    }
}

/// A name for a turn that no other turn has, on this Host or on one the agent may move to: the
/// id of the message it answers, without the mark that says it is a message. A turn's number
/// is not such a name, because an agent that moves starts counting again.
pub(super) fn turn_name(message_id: &str) -> &str {
    message_id.strip_prefix("u-").unwrap_or(message_id)
}

/// The log item for a piece of a conversation.
pub(super) fn written(piece: &Entry, ts_ms: i64) -> Result<NewItem, ActorError> {
    piece.to_item(ts_ms).map_err(|error| {
        ActorError::Corrupt(format!("a piece of a turn could not be written: {error}"))
    })
}

/// What is known of a turn besides how it went: told with its end.
#[derive(Debug, Clone, Default)]
pub(super) struct Facts {
    pub(super) trace_id: Option<String>,
    pub(super) model: Option<String>,
    pub(super) tokens: Option<(u64, u64)>,
    pub(super) total: Option<(u64, u64)>,
    pub(super) base: Option<(u64, u64)>,
    pub(super) context: Option<u64>,
    pub(super) limits: Option<(i64, serde_json::Value)>,
    pub(super) compacted: Option<Boundary>,
    pub(super) gauge: Option<u64>,
    pub(super) backend: &'static str,
    pub(super) concluded: bool,
    pub(super) per_turn_cost: Option<u64>,
    pub(super) provider_usage: Vec<clarp_kernel::usage::ProviderUse>,
    pub(super) cost: Option<u64>,
    pub(super) cost_before: Option<u64>,
    /// How many notes the turn left for its user.
    pub(super) notes: u32,
    /// How many of its calls came already done, and are counted only here ([`LiveTurn`]).
    pub(super) came_done: u32,
    /// The tool process had to be killed with SIGKILL after an unanswered Stop (issue #889).
    pub(super) forced_stop: bool,
}

/// What the user's compaction whose turn ended in this batch did, in the same write: from the
/// tool's record of it in that turn, else from how the turn ended. Nothing for any other turn.
pub(super) fn compaction_said(batch: &mut Batch<'_>, turn: TurnId, facts: &Facts) {
    let Some(owed) = batch
        .agent()
        .compaction_owed()
        .filter(|owed| owed.id == turn)
        .cloned()
    else {
        return;
    };
    let model = facts.model.as_deref().unwrap_or_default();
    let said = LastCompaction {
        decided: compaction::decide(
            &owed.outcome,
            facts.compacted,
            facts.gauge,
            model,
            facts.concluded,
        ),
        backend: facts.backend.to_string(),
        at: owed.ended_at_ms,
    };
    let command = Command::RecordCompaction { turn, said };
    // Owed by this very batch: the agent takes it.
    let _ = batch.command(command, owed.ended_at_ms);
}

/// Uniform Unix signal name for turns ended by a signal from outside (issue #889).
pub(super) fn signal_name(signal: i32) -> String {
    match signal {
        2 => "SIGINT".to_owned(),
        9 => "SIGKILL".to_owned(),
        15 => "SIGTERM".to_owned(),
        other => format!("signal {other}"),
    }
}

/// How the turn that has just ended in this batch ended, for the row that closed it. What the
/// user's compaction did, when the turn was one, is written with it.
pub(super) fn closing(batch: &mut Batch<'_>, turn: TurnId, closes: &str, facts: Facts) -> Option<Entry> {
    compaction_said(batch, turn, &facts);
    let ended = batch.agent().last().filter(|last| last.id == turn)?;
    let mut end = TurnEnd::of(ended, closes)?;
    // A failure is told with the model the turn ran on, which the settled turn does not hold.
    if matches!(ended.outcome, clarp_kernel::turn::Outcome::Failed { .. }) {
        let model = facts.model.as_deref().unwrap_or_default();
        end.reason = clarp_kernel::conversation::end_reason(&ended.outcome, model);
    }
    // A Stop that the tool did not answer in time and had to be force-ended says so the same
    // way on every backend (issue #889).
    if matches!(ended.outcome, clarp_kernel::turn::Outcome::Stopped { .. })
        && facts.forced_stop
        && let Some(reason) = end.reason.as_deref()
    {
        end.reason = Some(if let Some(prefix) = reason.strip_suffix('.') {
            format!("{prefix} (it did not answer, so it was ended).")
        } else {
            format!("{reason} (it did not answer, so it was ended).")
        });
    }
    end.note_count = facts.notes;
    // Every call the turn made is counted, as those who watched it were shown them: one that
    // came already done was never told as the turn's activity (issue 801).
    end.tool_count = end.tool_count.saturating_add(facts.came_done);
    end.trace_id = facts.trace_id;
    end.model = facts.model;
    end.tokens_in = facts.tokens.map(|(tokens_in, _)| tokens_in);
    end.tokens_out = facts.tokens.map(|(_, tokens_out)| tokens_out);
    // A tool that told its conversation's running total: the turn's share is what the total
    // grew by. Where what it stood at before is not known, the share is not either, and the
    // total is kept for the turn after.
    if let Some((tokens_in, tokens_out)) = facts.total {
        let share = clarp_kernel::usage::share(facts.base, (tokens_in, tokens_out));
        end.tokens_in = share.map(|(took_in, _)| took_in);
        end.tokens_out = share.map(|(_, took_out)| took_out);
        end.total = batch.agent().backend_session().map(|session| Total {
            session: session.to_string(),
            tokens_in,
            tokens_out,
        });
    }
    end.context_tokens = facts.context;
    end.limits = facts.limits.map(|(at_ms, said)| LimitsSaid { at_ms, said });
    // What the tool tells of cost is what its whole conversation has cost so far: the turn's
    // share is what that grew by. Where what it stood at before is not known (a session that
    // was taken up, or one from before totals were kept), or the total fell, the share is not
    // known either, and the total is kept for the turn after.
    end.cost_micros = facts.per_turn_cost;
    end.provider_usage = facts.provider_usage;
    if let Some(so_far) = facts.cost {
        end.cost_micros = clarp_kernel::usage::rise(facts.cost_before, so_far);
        end.cost_so_far = batch.agent().backend_session().map(|session| CostSoFar {
            session: session.to_string(),
            micros: so_far,
        });
    }
    Some(Entry::TurnEnd(end))
}

/// Writes that tool work followed these replies: what they said was said along the way.
pub(super) fn follow(
    batch: &mut Batch<'_>,
    said: Vec<String>,
    turn: TurnId,
    ts_ms: i64,
) -> Result<(), ActorError> {
    for reply in said {
        let part = Entry::Commentary(Commentary::of(&reply, turn.0));
        batch.item(written(&part, ts_ms)?);
    }
    Ok(())
}

/// A turn that was interrupted cut its tools off: a use that had not returned never will.
/// Each is written once more, as interrupted, so that the row it is shown on says so and
/// whoever follows the conversation is given that row again. A turn that ended any other
/// way leaves its tools' uses as they are.
pub(super) fn cut_off(
    batch: &mut Batch<'_>,
    calls: &mut Vec<ToolCall>,
    first_written: &HashMap<String, i64>,
    end: &Entry,
    ts_ms: i64,
) -> Result<(), ActorError> {
    if !matches!(end, Entry::TurnEnd(end) if end.status == "interrupted") {
        return Ok(());
    }
    for mut call in calls.drain(..) {
        call.status = ToolStatus::Interrupted;
        call.ended_at_ms = Some(ts_ms);
        // A call that is a row by itself keeps the time of its first writing.
        let at = match call.reply {
            None => first_written.get(&call.id).copied().unwrap_or(ts_ms),
            Some(_) => ts_ms,
        };
        batch.item(written(&Entry::Tool(call), at)?);
    }
    Ok(())
}

/// What the conversation keeps of what an agent said in a turn that began this way. An
/// answer to a heartbeat that says no more than that nothing is to be done is kept as one
/// line that says so, and so is that word alone in any other turn
/// ([`clarp_kernel::heartbeat::kept`]).
/// The words a reply keeps, and whether it is a leader's tick that found nothing to do: such a
/// tick says so in words of the Host's.
pub(super) fn kept_words(text: String, origin: &Origin) -> (String, bool) {
    let (text, idle) = if origin.name() == clarp_kernel::teams::runtime::LEADER_TICK {
        match clarp_kernel::teams::runtime::leader_reply(&text) {
            Some(text) => (text, false),
            None => (clarp_kernel::teams::runtime::NOTHING_TO_DO.into(), true),
        }
    } else {
        (text, false)
    };
    (kept(text, origin), idle)
}

pub(super) fn kept(text: String, origin: &Origin) -> String {
    if !text.contains(clarp_kernel::heartbeat::OK) {
        return text;
    }
    clarp_kernel::heartbeat::kept(&text, origin.name() == "heartbeat").0
}

pub(super) fn show(drafts: &mut Vec<Draft>, turn: TurnId, origin: &Origin, live: LiveReply, ts_ms: i64) {
    let text = kept(live.text, origin);
    // An answer that is no answer is not shown while it is written.
    if text.is_empty()
        || text == clarp_kernel::heartbeat::NOTHING_TO_DO
        || (origin.name() == clarp_kernel::teams::runtime::LEADER_TICK
            && clarp_kernel::teams::runtime::leader_reply(&text).is_none())
    {
        drafts.retain(|draft| draft.id != live.id);
        return;
    }
    match drafts.iter_mut().find(|draft| draft.id == live.id) {
        Some(draft) => draft.text = text,
        None => drafts.push(Draft {
            id: live.id,
            turn: turn.0,
            text,
            revision: 0,
            ts_ms,
            origin: origin.clone(),
        }),
    }
}



mod actor;
