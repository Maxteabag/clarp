//! Steering evidence observation, early answer/stop turn ending, and silent-exit settlement.

use super::super::*;

/// Applies a steering observation to live turn state, speech settings, and shown rows.
#[allow(clippy::too_many_arguments)]
pub(super) fn observe_steering_evidence(
    shown_hub: &mut clarp_kernel::live::Hub,
    shown_events: &mut Vec<serde_json::Value>,
    live: &mut LiveTurn,
    event: &serde_json::Value,
    batch: &mut Batch<'_>,
    t: i64,
    out: &mut Outputs,
    revealed_at: &mut Option<i64>,
) -> Result<(), ActorError> {
    let facts = live.facts();
    let rows = conversation::OpenRows {
        drafts: &live.drafts,
        calls: &live.calls,
    };
    let read_before = out.joined_reads.len();
    let separate_before = live.steering.separate.is_some();
    if let Some(sharing) = live
        .steering
        .observe(event, batch, facts, (&live.last_row, rows), t, out)?
    {
        if sharing.user && !live.in_call {
            live.speak = sharing.speak;
        } else {
            live.speak |= sharing.speak;
        }
        if sharing.revealed {
            *revealed_at = Some(t);
        }
        out.changed.status = true;
    }
    if out.joined_reads.len() > read_before {
        let own_turn = !separate_before && live.steering.separate.is_some();
        let shown = Shown {
            hub: shown_hub,
            now: t,
            events: shown_events,
        };
        live.said.read(own_turn, shown);
        let read: Vec<String> = out.joined_reads[read_before..]
            .iter()
            .map(|read| read.row.clone())
            .collect();
        let events = shown_hub.read_rows(&read, t);
        shown_events.extend(events);
    }
    Ok(())
}

/// Ends the turn at the tool's answer or stop boundary before the child process exits.
/// Returns `true` if the turn ended early and reading should break.
pub(super) fn try_end_turn_early(
    turn_notes: (u64, u32),
    live: &mut LiveTurn,
    turn: TurnId,
    stop_end: bool,
    batch: &mut Batch<'_>,
    t: i64,
) -> Result<bool, ActorError> {
    let answered = std::mem::take(&mut live.answered);
    let ends_at = if stop_end {
        Some(EndsAt::Stop)
    } else if answered && lingering::ends_at_answer(live, batch.agent(), EndsAt::Answer) {
        Some(EndsAt::Answer)
    } else {
        None
    };
    let Some(at) = ends_at else {
        return Ok(false);
    };
    live.steering.finish_read(batch, t)?;
    let outcome = match at {
        EndsAt::Answer => RunOutcome::Completed,
        EndsAt::Stop => RunOutcome::Interrupted {
            reason: "the turn was stopped".to_string(),
        },
    };
    if batch
        .command(Command::TurnEnded { turn, outcome }, t)
        .is_ok()
    {
        if let Some(end) = closing(
            batch,
            turn,
            &live.last_row,
            Facts {
                notes: notes_of(turn_notes, turn),
                ..live.facts()
            },
        ) {
            cut_off(batch, &mut live.calls, &live.first_written, &end, t)?;
            batch.item(written(&end, t)?);
        }
        live.ended_at = Some(at);
        return Ok(true);
    }
    Ok(false)
}

/// Settles a turn whose process exited without the backend reporting a terminal outcome.
#[allow(clippy::too_many_arguments)]
pub(super) fn settle_silent_exit(
    backend: &dyn Backend,
    cwd: &Path,
    turn_notes: (u64, u32),
    live: &mut LiveTurn,
    turn: TurnId,
    batch: &mut Batch<'_>,
    now_ms: i64,
    out: &mut Outputs,
    revealed_at: &mut Option<i64>,
    cut_short_candidate: &mut Option<(Origin, bool, bool, Vec<u64>)>,
) -> Result<(), ActorError> {
    if !live.over
        || !batch
            .agent()
            .live()
            .is_some_and(|held| held.id() == turn && held.has_process())
    {
        return Ok(());
    }
    let reason = "the tool ended and nothing said how";
    if steering::recover_reads(batch, backend, cwd, live.open_rows(), now_ms, out)? {
        *revealed_at = Some(now_ms);
    }
    live.steering.finish_read(batch, now_ms)?;
    let stopping = batch.agent().stopping().is_some();
    *cut_short_candidate = Some((
        live.origin.clone(),
        stopping,
        live.stopped_by_shim,
        Actor::cut_short_seqs(batch.agent(), turn),
    ));
    let outcome = RunOutcome::Interrupted {
        reason: reason.to_string(),
    };
    let ended = batch
        .command(Command::TurnEnded { turn, outcome }, now_ms)
        .is_ok();
    if ended && !stopping {
        let notice = ending_notice(
            turn,
            turn_name(&live.message_id),
            "turn-interrupted",
            reason,
            live.trace_id.clone(),
        );
        live.last_row = notice.id().to_string();
        batch.item(written(&notice, now_ms)?);
    }
    if ended
        && let Some(end) = closing(
            batch,
            turn,
            &live.last_row,
            Facts {
                notes: notes_of(turn_notes, turn),
                ..live.facts()
            },
        )
    {
        cut_off(batch, &mut live.calls, &live.first_written, &end, now_ms)?;
        batch.item(written(&end, now_ms)?);
    }
    Ok(())
}
