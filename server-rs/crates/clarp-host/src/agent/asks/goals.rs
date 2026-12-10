//! Background jobs, delegations, bookkeeping, and goal query asks for [`Worker::handle`].

use super::super::*;
use super::AskOutcome;

impl Worker {
    pub(super) fn handle_goal_ask(&mut self, ask: Ask, now: i64) -> Result<AskOutcome, ActorError> {
        let Some(actor) = self.actor.as_mut() else {
            return Ok(None);
        };
        let done = match ask {
            Ask::Job {
                mut command,
                origin,
                answer,
            } => {
                if let (JobCommand::Register { metadata, .. }, Some(origin)) =
                    (&mut command, origin)
                {
                    let bound = actor.helper_context().1.filter(|native| {
                        actor
                            .provider_session(native)
                            .is_some_and(|s| s.ended_at.is_none() || s.newest_owner().is_some())
                    });
                    *metadata = origin
                        .metadata(
                            &self.setup.record.agent_id,
                            &self.setup.record.backend,
                            bound,
                        )
                        .unwrap_or(Value::Null);
                }
                answered(
                    actor.job(command, now, || self.setup.revisions.next(now)),
                    answer,
                )?
            }
            Ask::JobRecord { id, answer } => {
                read(Ok(actor.jobs().get(&id).cloned()), answer)?;
                return Ok(None);
            }
            Ask::JobTimeline { id, limit, answer } => {
                read(actor.job_timeline(&id, limit), answer)?;
                return Ok(None);
            }
            Ask::Delegation { command, answer } => {
                let result = (|| -> Result<DelegationState, ActorError> {
                    let mut version = None;
                    let mut activity = None;
                    let mut baseline = 0;
                    let mut applied = None;
                    let (prior, accepted) = match command {
                        #[cfg(test)]
                        DelegationCommand::Receipt { id, caller } => {
                            let written = actor.as_delegate(&id, Some(&caller), |a| {
                                a.keep(
                                    &Kept {
                                        applied_cursor: Some((&id, 0)),
                                        ..Kept::default()
                                    },
                                    now,
                                )
                            })?;
                            (None, written.is_some())
                        }
                        DelegationCommand::ListenerRead(id, caller, initial, known) => {
                            let accepted = actor.admits_delegate(&id, Some(&caller));
                            if accepted {
                                let progress = actor.applied_bookkeeping(&id, initial)?;
                                version = Some(actor.activity_version(&progress)?);
                                if version != known {
                                    activity = Some(actor.listener_activity(
                                        &id,
                                        &caller,
                                        &progress,
                                        crate::wire::row,
                                    )?);
                                }
                                applied = Some(progress);
                            }
                            (None, accepted)
                        }
                        DelegationCommand::ListenerWrite(id, caller, initial, update) => {
                            let accepted = actor.admits_delegate(&id, Some(&caller));
                            if accepted {
                                actor.keep_listener(&id, initial, update, now)?;
                            }
                            (None, accepted)
                        }
                        DelegationCommand::Applied(id, initial) => {
                            applied = Some(actor.applied_bookkeeping(&id, initial)?);
                            (None, true)
                        }
                        DelegationCommand::Baseline(offset) => {
                            baseline = actor.delegation_baseline(offset)?;
                            (None, true)
                        }
                        DelegationCommand::Inspect(id) => (
                            match id {
                                Some(id) => actor.recorded_delegation(&id)?,
                                None => None,
                            },
                            true,
                        ),
                        DelegationCommand::Change(t) => {
                            let id = match &t {
                                clarp_actor::delegation::Transition::Start { binding }
                                | clarp_actor::delegation::Transition::Stop { binding, .. } => {
                                    binding.delegation_id.clone()
                                }
                            };
                            let accepted = actor.change_delegation(t, now)?;
                            (actor.recorded_delegation(&id)?, accepted)
                        }
                    };
                    Ok(DelegationState {
                        version,
                        activity,
                        applied,
                        baseline,
                        active: actor.active_delegation().cloned(),
                        prior,
                        accepted,
                    })
                })();
                match result {
                    Ok(state) => {
                        let _ = answer.send(Ok(state));
                        return Ok(None);
                    }
                    Err(error) => {
                        let _ = answer.send(Err(unavailable(&error)));
                        return Err(error);
                    }
                }
            }
            Ask::Bookkeeping { cmd, answer } => {
                answered(crate::bookkeeping::execute(actor, cmd, now), answer)?
            }
            Ask::KeeperEvents {
                plan,
                after,
                answer,
            } => {
                let page = actor.next_goal_event_id().and_then(|next| {
                    let after = clarp_goals_domain::events::clamp_keeper_event_cursor(after, next);
                    actor
                        .goal_events(
                            &plan,
                            after,
                            clarp_goals_domain::events::KEEPER_EVENTS_PAGE_LIMIT,
                        )
                        .map(|(events, more)| (after, events, more))
                });
                read(page, answer)?;
                return Ok(None);
            }
            Ask::GoalEvents {
                plan,
                after,
                limit,
                answer,
            } => {
                read(actor.goal_events(&plan, after, limit), answer)?;
                return Ok(None);
            }
            Ask::GoalList { now_ms, answer } => {
                read(Ok(actor.goals().list(now_ms)), answer)?;
                return Ok(None);
            }
            Ask::GoalShowForClient { now_ms, answer } => {
                read(Ok(actor.goals().show_for_client(now_ms)), answer)?;
                return Ok(None);
            }
            Ask::GoalGet {
                plan_id,
                now_ms,
                answer,
            } => {
                read(Ok(actor.goals().get(&plan_id, now_ms)), answer)?;
                return Ok(None);
            }
            Ask::GoalReadDocument {
                plan_id,
                name,
                revision,
                answer,
            } => {
                read(
                    Ok(actor
                        .goals()
                        .read(&plan_id, &name, revision)
                        .map_err(|why| why.to_string())),
                    answer,
                )?;
                return Ok(None);
            }
            _ => unreachable!("non-goal ask dispatched to handle_goal_ask"),
        };
        Ok(Some(done))
    }
}
