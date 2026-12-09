//! Conversation reads, helper/provider reads, labels, imports, and terminal facts for
//! [`Worker::handle`].

use super::super::*;
use super::AskOutcome;

impl Worker {
    pub(super) fn handle_read_ask(&mut self, ask: Ask, now: i64) -> Result<AskOutcome, ActorError> {
        let Some(actor) = self.actor.as_mut() else {
            return Ok(None);
        };
        let done = match ask {
            Ask::Queue { answer } => {
                let waiting = actor.queue().map(|waiting| (waiting, actor.queue_state()));
                read(waiting, answer)?;
                return Ok(None);
            }
            Ask::Experience { since, now, answer } => {
                let facts = actor.queue().and_then(|queue| {
                    let status = actor.status();
                    let parked = status.live.and_then(|live| {
                        live.parked
                            .filter(|turn| {
                                clarp_kernel::experience::is_user_wait(
                                    &turn.origin,
                                    &live.client_id,
                                    actor.live_sender_agent_id(turn.id).is_some(),
                                )
                            })
                            .map(|turn| turn.accepted_at_ms)
                    });
                    Ok(crate::experience_watch::AgentFacts {
                        queue,
                        parked,
                        paused: status.paused,
                        window: actor.experience_window(since, now)?,
                    })
                });
                read(facts, answer)?;
                return Ok(None);
            }
            Ask::OpeningRow { id, answer } => {
                read(actor.opening_row(&id), answer)?;
                return Ok(None);
            }
            Ask::Fate { message_id, answer } => {
                read(actor.fate_of(&message_id), answer)?;
                return Ok(None);
            }
            Ask::UnrunRequest {
                message_id,
                requester,
                answer,
            } => {
                read(actor.unrun_request(&message_id, &requester), answer)?;
                return Ok(None);
            }
            Ask::Standing { turn, answer } => {
                read(actor.standing_of(turn), answer)?;
                return Ok(None);
            }
            Ask::RunningTrace { turn, answer } => {
                read(actor.running_trace(turn), answer)?;
                return Ok(None);
            }
            Ask::Shown { answer } => {
                read(Ok(actor.shown_whole(now)), answer)?;
                return Ok(None);
            }
            Ask::SaidSoFar { most, answer } => {
                read(actor.said_so_far(most), answer)?;
                return Ok(None);
            }
            Ask::Import {
                from,
                backend_session,
                rows,
                answer,
            } => answered(actor.import(&from, backend_session, rows, now), answer)?,
            Ask::TakeUp {
                helpers,
                session,
                rows,
                answer,
            } => {
                let result = actor.take_up(&session, rows, now);
                if matches!(&result, Ok((Ok(_), _)))
                    && let Some(source) = helpers
                {
                    self.helper_source = Some(source);
                    self.helper_owner = Some((self.setup.record.cwd.clone(), session));
                    self.helper_generation += 1;
                }
                answered(result, answer)?
            }
            Ask::RefreshTelling => {
                let told = self.setup.telling.of(&self.setup.record);
                self.setup.profile.told = Some(told.clone());
                actor.retell(Some(told));
                return Ok(None);
            }
            Ask::ExpireProviderLinks(native) => {
                if actor.expire_provider_links(&native, now)? {
                    self.publish_view();
                }
                return Ok(None);
            }
            Ask::HistoricalRead {
                source,
                visit,
                generation,
            } => {
                if generation != self.helper_generation {
                    return Ok(None);
                }
                self.historical_reading = false;
                if let Some(visit) = visit {
                    if source.has_uncommitted_bytes(&visit.cursor) {
                        self.historical_sources.insert(visit.native.clone(), source);
                    }
                    let revisions = &self.setup.revisions;
                    let out = actor.apply_provider_visit(visit, now, || revisions.next(now))?;
                    self.after(out);
                }
                return Ok(None);
            }
            Ask::HelperRead {
                source,
                provider,
                more_helpers,
                cwd,
                session,
                generation,
                changed,
            } => {
                if self.helper_generation == generation {
                    if self.setup.record.cwd == cwd
                        && actor
                            .helper_context()
                            .1
                            .unwrap_or(&self.setup.profile.conversation_id)
                            == session.as_str()
                    {
                        {
                            if provider.is_none() {
                                self.provider_retry_at =
                                    Some(Instant::now() + Duration::from_secs(1));
                            }
                            if more_helpers {
                                self.helper_clock.finish_later();
                            }
                            let mut jobs_changed = false;
                            if let Some(visit) = provider {
                                let more = !visit.eof;
                                let revisions = &self.setup.revisions;
                                let applied = actor
                                    .apply_provider_visit(visit, now, || revisions.next(now))?;
                                jobs_changed = applied.changed.jobs;
                                if more && actor.helper_context().0 {
                                    self.provider_requested = true;
                                }
                            }
                            actor.track_helpers(&mut self.helper_rows)?;
                            let mut out = actor.refresh_helpers(
                                &mut self.helper_rows,
                                changed,
                                now,
                                |cell, imported, turn| source.apply(cell, imported, turn),
                            )?;
                            if out.changed.conversation {
                                self.helper_change_session = Some(session);
                            }
                            out.changed.jobs |= jobs_changed;
                            if out.changed.conversation || out.changed.jobs {
                                self.after(out);
                            }
                        }
                        self.helper_source = Some(source);
                    } else {
                        self.helper_source = Some(Default::default());
                        self.helper_owner = None;
                    }
                }
                return Ok(None);
            }
            Ask::Tail {
                limit,
                which,
                answer,
            } => {
                // A chat once read as a helper's stays one ([`Actor::chat_of`]).
                let which = actor.chat_of(which, now);
                read(actor.tail_of(limit, which), answer)?;
                return Ok(None);
            }
            Ask::After {
                revision,
                limit,
                which,
                answer,
            } => {
                let which = actor.chat_of(which, now);
                read(actor.after_of(revision, limit, which), answer)?;
                return Ok(None);
            }
            Ask::Before {
                id,
                limit,
                which,
                answer,
            } => {
                let which = actor.chat_of(which, now);
                read(actor.before_of(&id, limit, which), answer)?;
                return Ok(None);
            }
            Ask::Label { text, answer } => {
                answered(actor.label(&text, now).map(|out| ((), out)), answer)?
            }
            Ask::RetireLabel { set_at_ms, answer } => {
                answered(actor.retire_label(set_at_ms, now), answer)?
            }
            Ask::Publish { assets, answer } => {
                let kept = Kept {
                    media: &assets,
                    ..Kept::default()
                };
                answered(actor.keep(&kept, now).map(|out| ((), out)), answer)?
            }
            Ask::Row { id, answer } => {
                read(actor.row(&id), answer)?;
                return Ok(None);
            }
            Ask::Delivery {
                mut turns,
                query,
                scope,
                answer,
            } => {
                let top = actor.delivery(&mut turns, &query, &scope);
                read(Ok((turns, top)), answer)?;
                return Ok(None);
            }
            Ask::RevisionAt { ts_ms, answer } => {
                read(actor.revision_at(ts_ms), answer)?;
                return Ok(None);
            }
            Ask::TerminalFacts { answer } => {
                if let Err(why) = actor.require_here() {
                    let _ = answer.send(Err(unavailable(&why)));
                    return Ok(None);
                }
                // Its OpenCode in a terminal finds the agent's own database, as its turns do.
                opencode_lane::store(
                    &self.setup.record,
                    &self.setup.profile.dir,
                    actor.status().backend_session,
                );
                let profile = actor.profile();
                // A turn of the agent is told the agent's name and where its tools find
                // their Host: so is its tool in a terminal.
                let named = (
                    clarp_backend::SESSION_ENV.to_string(),
                    profile.session.clone(),
                );
                let facts = TerminalFacts {
                    tool_session: actor.status().backend_session,
                    cwd: profile.cwd.clone(),
                    env: std::iter::once(named)
                        .chain(profile.tool_env.iter().cloned())
                        .collect(),
                    run_dir: profile.run_dir.clone(),
                };
                read(Ok(facts), answer)?;
                return Ok(None);
            }
            Ask::Explained { item, fields } => {
                // Whoever watches is told with what else is shown, after this.
                actor.shown_patch(&item, &fields, now);
                return Ok(None);
            }
            _ => unreachable!("non-read ask dispatched to handle_read_ask"),
        };
        Ok(Some(done))
    }
}
