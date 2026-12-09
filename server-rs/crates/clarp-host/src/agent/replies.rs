//! Small helpers shared by the thread and the handle: telling the thread, answering an ask,
//! and the refusal an agent gives.

use super::*;

/// Passes what the thread of one attempt of a turn says on to the agent's thread.
pub(super) fn tell(tx: &mpsc::Sender<Ask>, turn: TurnId, attempt: u32, told: Told) {
    let ask = match told {
        Told::SpoolChanged => Ask::SpoolChanged,
        Told::Gone => Ask::ShimGone { turn, attempt },
        Told::Failed(reason) => Ask::LaunchFailed {
            turn,
            attempt,
            reason,
            opening_tries: None,
        },
        Told::OpeningGaveUp { tries, reason } => Ask::LaunchFailed {
            turn,
            attempt,
            reason,
            opening_tries: Some(tries),
        },
    };
    let _ = tx.send(ask);
}

/// The answer that is owed to whoever asked for a command, to be given once what follows
/// from the command is done and published: what they read next is what they were told.
pub(super) type Owed = Box<dyn FnOnce() + Send>;

/// Nobody asked: nothing is owed.
pub(super) fn nobody() -> Owed {
    Box::new(|| {})
}

/// The result of a command, for the thread to go on with what follows from it, and the
/// answer that is owed for it. A command that failed is answered at once.
/// Whom a turn that begins works for, as its working state says it: the agents when another
/// agent's message began it and this agent can leave a note (its profile says so), with that
/// agent named when it is one of this Host; the user otherwise. A mark that cannot be read is
/// the user's: nothing is hidden by a fault.
pub(super) fn working_with(
    actor: &Actor,
    live: &clarp_actor::LiveStatus,
    hub: &Hub,
) -> wire::WorkingWith {
    if !actor.profile().hides_coordination {
        return wire::WorkingWith::User;
    }
    let Ok(Some(sender)) = actor.mark(live.turn.0) else {
        return wire::WorkingWith::User;
    };
    if sender.is_empty() {
        return wire::WorkingWith::Agents { sender: None };
    }
    let known = hub.queue_directory().and_then(|directory| {
        directory
            .named(&sender)
            .map(|member| member.record.persona.clone())
    });
    wire::WorkingWith::Agents {
        sender: known.map(|name| (sender, name)),
    }
}

pub(super) fn tell_work(
    hub: &Hub,
    actor: &Actor,
    record: &AgentRecord,
    status: &Status,
    backend: &str,
    (ended, stalled_since): (Option<&TurnEnd>, Option<i64>),
    now: i64,
) {
    let mut state = wire::state(record, status, backend, ended);
    let mut activity = wire::activity(record, status);
    wire::mark_stall(&mut activity, stalled_since);
    if let Some(live) = &status.live
        && matches!(
            state["kind"].as_str(),
            Some("thinking" | "tool" | "compacting")
        )
    {
        let who = working_with(actor, live, hub);
        // State-watcher events identify the audience through the trace on that event.
        // A reconnect has no trace, but a hidden turn still needs its activity veiled.
        if state["detail"]["trace_id"]
            .as_str()
            .is_some_and(|trace| !trace.is_empty())
        {
            who.tell(&mut state);
        }
        if hub
            .queue_directory()
            .is_none_or(|directory| crate::hidden_coordination::hides(&directory, &record.agent_id))
            && let Some(headline) = who.headline()
        {
            clarp_kernel::hidden_coordination::veil_detail(&mut state["detail"], &headline);
            clarp_kernel::hidden_coordination::veil_activity(&mut activity, &headline);
        }
    }
    hub.publish(state, now);
    hub.publish(activity, now);
}

pub(super) fn launch_permitted(tx: &mpsc::Sender<Ask>, turn: TurnId, attempt: u32) -> bool {
    let (answer, permit) = mpsc::sync_channel(1);
    tx.send(Ask::LaunchPermit {
        turn,
        attempt,
        answer,
    })
    .is_ok()
        && permit.recv().unwrap_or(false)
}

pub(super) fn answered<T: Send + 'static>(
    result: Result<(T, Outputs), ActorError>,
    answer: Answer<T>,
) -> Result<(Outputs, Owed), ActorError> {
    match result {
        Ok((value, out)) => {
            let owed: Owed = Box::new(move || {
                let _ = answer.send(Ok(value));
            });
            Ok((out, owed))
        }
        Err(error) => {
            let _ = answer.send(Err(unavailable(&error)));
            Err(error)
        }
    }
}

/// Answers a question that changes nothing.
pub(super) fn read<T>(result: Result<T, ActorError>, answer: Answer<T>) -> Result<(), ActorError> {
    match result {
        Ok(value) => {
            let _ = answer.send(Ok(value));
            Ok(())
        }
        Err(error) => {
            let _ = answer.send(Err(unavailable(&error)));
            Err(error)
        }
    }
}

/// While an agent cannot be opened, whoever asks is told why instead of being left waiting.
/// Returns false when the agent was closed meanwhile.
pub(super) fn refuse_for(
    rx: &mpsc::Receiver<Ask>,
    wait: Duration,
    why: &str,
    amended: &mut dyn FnMut(AgentRecord),
) -> bool {
    let until = Instant::now() + wait;
    loop {
        let refusal = || Unavailable::new(format!("the agent cannot be opened: {why}"));
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(Ask::SetMove { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::LaunchPermit { answer, .. }) => drop(answer.send(false)),
            Ok(Ask::Send { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::LeaveNote { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Stop { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Repair { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Resume { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::StartAgain { answer }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::RotateSession { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Queue { answer }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Experience { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::OpeningRow { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Fate { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::UnrunRequest { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Standing { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::RunningTrace { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Shown { answer }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::SaidSoFar { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Import { answer, .. } | Ask::TakeUp { answer, .. }) => {
                drop(answer.send(Err(refusal())));
            }
            Ok(Ask::ChangeTool { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::TransitHold { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Withdraw { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::SendNow { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::TakeOver { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Steer { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Reword { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Note { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Tail { answer, .. } | Ask::After { answer, .. }) => {
                drop(answer.send(Err(refusal())));
            }
            Ok(Ask::Before { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Label { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::RetireLabel { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Job { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Publish { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::TakePlans { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::TakeLibrary { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Hold { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::TerminalFacts { answer }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::OpenTerminal { answer }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::JobRecord { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::JobTimeline { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Bookkeeping { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Delegation { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::KeeperEvents { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::GoalEvents { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::GoalList { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::GoalShowForClient { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::GoalGet { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::GoalReadDocument { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Row { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Delivery { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::RevisionAt { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::Goal { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::NativeGoal { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::NativeGoalReply {
                answer: Some(answer),
                ..
            }) => drop(answer.send(Err(refusal()))),
            Ok(
                Ask::NativeGoalReply { answer: None, .. }
                | Ask::NativeGoalSeen(_)
                | Ask::NativeGoalWatchLost
                | Ask::NativeGoalReconciled(_)
                | Ask::NativeGoalRetired { .. }
                // Its answer is dropped: the launch that asked takes that as a no.
                | Ask::ClaudeLane(_)
                | Ask::CodexLaneFull(_)
                // An agent that is gone runs no attempt.
                | Ask::MuseMissed(_)
                | Ask::MuseTake
                | Ask::MuseTaken
                | Ask::OpenCodeOwnServer(_),
            ) => {}
            Ok(Ask::Artifact { answer, .. }) => drop(answer.send(Err(refusal()))),
            Ok(Ask::ClaimLine { answer }) => drop(answer.send(Err(refusal()))),
            Ok(
                Ask::LineBegun { answer, .. }
                | Ask::LineEnded { answer, .. }
                | Ask::LineAnnounced { answer, .. },
            ) => drop(answer.send(Err(refusal()))),
            Ok(
                Ask::SpoolChanged
                | Ask::MirrorPlayback(_)
                | Ask::TakeoverHeld { .. }
                | Ask::TransitCheckpointHeld { .. }
                | Ask::ShimGone { .. }
                | Ask::LaunchFailed { .. }
                | Ask::LoginChanged
                | Ask::NetworkChecked { .. }
                | Ask::HelperRead { .. }
                | Ask::VisitProvider(_)
                | Ask::ExpireProviderLinks(_)
                | Ask::RefreshTelling
                | Ask::HistoricalRead { .. }
                | Ask::Terminal { .. }
                | Ask::AccountStop
                | Ask::AccountBack
                | Ask::AccountEnd
                | Ask::AccountHeld
                | Ask::Explained { .. },
            ) => {}
            // Who the agent is can be changed while it cannot be opened.
            Ok(Ask::Amended { record, taken }) => {
                amended(*record);
                let _ = taken.send(());
            }
            Ok(Ask::Close(closed)) => {
                drop(closed);
                return false;
            }
            Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => return true,
        }
    }
}
