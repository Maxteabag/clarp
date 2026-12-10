use super::*;

impl Desk {
    /// The openings of calls that are over, each read alone: one that cannot be read is left
    /// out and counted (`kept.rs`), and stops nothing.
    async fn archived_openings(app: &App) -> Result<Vec<clarp_kernel::rings::Ring>, Unavailable> {
        let rows = app.fleet.kept_rows("opening_history").await?;
        Ok(rows.read.into_iter().map(|(_, ring)| ring).collect())
    }

    /// The message journal proves which admission actually got the turn.
    /// Older messages without this receipt keep their ordinary audio.
    pub async fn recover_bindings(&self, app: &App) -> Result<(), Unavailable> {
        // The whole pass is asked again while the store does not answer, a few times, and then
        // the start stops, as for any store that does not answer. It may be: what was bound is
        // passed over.
        again(|| self.recovery_pass(app)).await
    }

    /// One pass over every opening: a failure is the agent's (it is held, and the pass goes on)
    /// or the store's (the pass ends, to be asked again).
    async fn recovery_pass(&self, app: &App) -> Result<(), Unavailable> {
        let _serial = self.opening_turn.lock().await;
        // Previous releases kept a trace index. It cannot establish turn
        // ownership and must not retain private tokens after their openings go.
        let old: Vec<(&'static str, String)> = app
            .fleet
            .kept_all("opening_audio")
            .await?
            .into_iter()
            .map(|(key, _)| ("opening_audio", key))
            .collect();
        if !old.is_empty() {
            app.fleet.change_together(Vec::new(), old).await?;
        }
        let mut records = Self::archived_openings(app).await?;
        {
            let mut held = self.books.lock().await;
            let books = Self::read(&mut held, app).await?;
            records.extend(books.rings.opening_records().cloned());
        }
        for r in records {
            let Some(member) = app.member(&r.session) else {
                continue;
            };
            let op = &r.opening;
            for (kind, admission) in [
                (
                    clarp_kernel::rings::binding::Kind::Initiative,
                    &op["intent"]["admission_id"],
                ),
                (
                    clarp_kernel::rings::binding::Kind::GreetingReply,
                    &op["greeting"]["client_msg_id"],
                ),
            ] {
                let Some(id) = admission.as_str() else {
                    continue;
                };
                if op["clip_bindings"].as_array().is_some_and(|all| {
                    all.iter()
                        .any(|b| b["admission_id"] == id && b["kind"] == json!(kind))
                }) {
                    continue;
                }
                let Err(why) = self.recover_clip(app, &member, &r.ring_id, kind, id).await else {
                    continue;
                };
                // An agent that does not answer now opens again by itself, and its lines could
                // then be said beside its call: it is held, and its binding is recovered when it
                // next hands a line over (`voice/held.rs`). Counted until then.
                if member.agent.opening_row(id).await.is_err() {
                    app.fleet.leave_out(UNBOUND, &r.ring_id);
                    let agent_id = member.record.agent_id.clone();
                    let entry = (r.ring_id.clone(), kind, id.to_string());
                    let mut unbound = self.unbound.lock().await;
                    let waiting = unbound.entry(agent_id.clone()).or_default();
                    if !waiting.contains(&entry) {
                        waiting.push(entry);
                    }
                    app.mouth.held.hold(&agent_id);
                    continue;
                }
                // The store did not answer: this pass ends, and is asked again.
                return Err(why);
            }
        }
        Ok(())
    }

    /// A process may stop between the intent commit and the agent's idempotent
    /// admission. Recover only the reservation that is still current.
    pub async fn recover_openings(&self, app: &App) -> Result<(), Unavailable> {
        use std::sync::atomic::Ordering;
        if self.openings_recovered.load(Ordering::Acquire) {
            return Ok(());
        }
        let _guard = self.opening_turn.lock().await;
        if self.openings_recovered.load(Ordering::Acquire) {
            return Ok(());
        }
        let pending = {
            let mut held = self.books.lock().await;
            let books = Self::read(&mut held, app).await?;
            let archived = Self::archived_openings(app).await?;
            books
                .rings
                .rings()
                .iter()
                .chain(archived.iter())
                .filter(|r| {
                    r.opening["retired"].is_null()
                        && matches!(
                            r.opening["intent"]["state"].as_str(),
                            Some("admitted" | "intended")
                        )
                })
                .map(|r| r.opening.clone())
                .collect::<Vec<_>>()
        };
        let mut all_settled = true;
        for op in pending {
            if let Err(why) = self.materialize(app, &op).await {
                if matches!(why.1, Some(clarp_kernel::agent::Refusal::Moved(_))) {
                    all_settled = false;
                } else {
                    return Err(why);
                }
            }
        }
        if all_settled {
            self.openings_recovered.store(true, Ordering::Release);
        }
        Ok(())
    }

    /// Prune after a day of retirement once the call is no longer live, even
    /// after its public history has rolled over. Remove its lookup keys together.
    pub async fn prune_openings(&self, app: &App) -> Result<(), Unavailable> {
        let _serial = self.opening_turn.lock().await;
        let mut held = self.books.lock().await;
        let books = Self::read(&mut held, app).await?;
        let now = app.clock.now_ms();
        let archived = Self::archived_openings(app).await?;
        let mut rings = books.rings.clone();
        let mut deletes = Vec::new();
        let mut hot_changed = false;
        for (ring, hot) in books
            .rings
            .opening_records()
            .map(|r| (r, true))
            .chain(archived.iter().map(|r| (r, false)))
        {
            let op = &ring.opening;
            let known = books
                .calls
                .of(op["principal"].as_str().unwrap_or(""))
                .iter()
                .find(|c| c.call_id == ring.call_id);
            use clarp_kernel::rings::binding::CallEnd;
            let ended = match known {
                Some(call) if call.state == "live" => CallEnd::Live,
                Some(call) => call.ended_at.map_or(CallEnd::Unknown, CallEnd::Ended),
                None => op["call_ended_at"]
                    .as_i64()
                    .map_or(CallEnd::Unknown, CallEnd::Ended),
            };
            if !clarp_kernel::rings::binding::expired(op["retired"]["at"].as_i64(), ended, now) {
                continue;
            }
            if hot {
                rings.forget_opening(&ring.ring_id);
                hot_changed = true;
            }
            deletes.push(("opening_history", ring.ring_id.clone()));
            deletes.push(("opening_by_call", ring.call_id.clone()));
            if let Some(token) = op["token"].as_str() {
                deletes.push(("opening_by_token", token.into()));
            }
            for binding in op["clip_bindings"].as_array().into_iter().flatten() {
                if let Some(key) = binding["turn_id"]
                    .as_u64()
                    .and_then(|turn| clarp_kernel::rings::binding::key(&ring.agent_id, turn))
                {
                    deletes.push(("opening_by_turn", key));
                }
            }
        }
        let mut writes = Vec::new();
        if hot_changed {
            writes.push((
                crate::calls::RINGS,
                crate::calls::RINGS_KEPT.into(),
                serde_json::to_vec(rings.rings()).map_err(|e| Unavailable::new(e.to_string()))?,
            ));
        }
        app.fleet.change_together(writes, deletes).await?;
        if hot_changed {
            self.bump_rings_generation();
        }
        books.rings = rings;
        Ok(())
    }

    pub async fn retire_openings(
        &self,
        app: &App,
        principal: Option<&str>,
    ) -> Result<(), Unavailable> {
        let _guard = self.opening_turn.lock().await;
        let retired = {
            let mut held = self.books.lock().await;
            let books = Self::read(&mut held, app).await?;
            let archived = Self::archived_openings(app).await?;
            books
                .rings
                .rings()
                .iter()
                .chain(archived.iter())
                .filter(|r| !r.opening.is_null() && r.opening["retired"].is_null())
                .filter_map(|r| {
                    let reason = if let Some(owner) = principal {
                        (r.opening["principal"] == owner).then(|| "auth_revoked".to_string())
                    } else {
                        let call = books.calls.by_id(&r.call_id, app.clock.now_ms())?;
                        (call["state"] != "live")
                            .then(|| format!("call_{}", call["reason"].as_str().unwrap_or("ended")))
                    }?;
                    Some((r.opening.clone(), reason))
                })
                .collect::<Vec<_>>()
        };
        for (op, reason) in retired {
            let row = self.queue_row(app, &op).await?;
            let id = op["ring_id"].as_str().unwrap_or("");
            let withdraw = self
                .with_opening(app, id, |rings, _, with, (out, _)| {
                    let generation = proven(with);
                    let world = rules::World {
                        now: with.at.now_ms,
                        generation: &generation,
                        host: with.at.host_id,
                        queue: &row,
                        fence: None,
                        nonce: "",
                        trace: "",
                    };
                    let changed = rings.change_opening(id, with.at.now_ms, out, |r, fx| {
                        fx.announce = rules::retire_current(&mut r.opening, &reason, &world, fx);
                    });
                    changed.is_some_and(|(_, fx)| fx.takes_waiter(&row, &op["intent"]["trace_id"]))
                })
                .await?;
            if withdraw
                && let Some(turn) = row["turn"].as_u64()
                && let Some(m) = op["session"].as_str().and_then(|s| app.member(s))
            {
                m.agent
                    .withdraw(clarp_kernel::turn::TurnId(turn), reason)
                    .await?;
            }
        }
        Ok(())
    }
}

