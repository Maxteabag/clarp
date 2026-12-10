mod deliver;

pub use deliver::resume;
#[cfg(test)]
pub(super) use deliver::{look_at_rings, said_in_the_call};
use deliver::{note, timer};

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::Duration;

use clarp_kernel::calls::{Asker, At, Call, Calls, Contact, Effects, Refused};
use clarp_kernel::rings::{self, Rings};
use serde_json::{Value, json};

use super::{
    AUDIT_KEPT, Books, Desk, KIND, PREFS_KEPT, PUSH_WAIT, Placing, RINGS, RINGS_KEPT,
    SETTINGS_KEPT, TAKING_KEPT, TIMER_SLACK, VOIP_KEPT, With, generation, live,
    member_by_agent_id, roster, text,
};
use crate::agent::Unavailable;
use crate::edge::App;
use crate::fleet::Directory;
use crate::ids;
use crate::unkept::RecordFailure;

impl Desk {
    pub(super) fn rings_generation(&self) -> u64 {
        self.rings_generation.load(Ordering::Acquire)
    }

    pub(super) fn bump_rings_generation(&self) {
        self.rings_generation.fetch_add(1, Ordering::Release);
    }

    /// One request on the calls. `ask` is given the calls, the moment, the agents that may
    /// be asked in, a new id for a call, and where to put what the request does beside its
    /// answer. What it did is done before this answers: kept, told, noted.
    pub async fn ask<T>(
        &self,
        app: &App,
        ask: impl FnOnce(&mut Calls, At, (&[Contact], &str), &mut Effects) -> T,
    ) -> Result<T, Unavailable> {
        let (answer, pushes) = self
            .ask_rings_with(app, None, true, false, |_, calls, with, (_, out)| {
                ask(calls, with.at, (with.roster, with.new_id), out)
            })
            .await?;
        self.push(app, pushes).await;
        Ok(answer)
    }

    async fn ask_light<T>(
        &self,
        app: &App,
        ask: impl FnOnce(&mut Calls, At, (&[Contact], &str), &mut Effects) -> T,
    ) -> Result<T, Unavailable> {
        let (answer, pushes) = self
            .ask_rings_with(app, None, false, false, |_, calls, with, (_, out)| {
                ask(calls, with.at, (with.roster, with.new_id), out)
            })
            .await?;
        self.push(app, pushes).await;
        Ok(answer)
    }

    pub(crate) async fn ask_public(
        &self,
        app: &App,
        ask: impl FnOnce(&mut Calls, At, (&[Contact], &str), &mut Effects) -> Result<Value, Refused>,
    ) -> Result<Result<Value, Refused>, Unavailable> {
        self.ask(app, |calls, at, roster, out| {
            ask(calls, at, roster, out)
                .map(|answer| crate::heard::call::project(app, calls, answer))
        })
        .await
    }

    pub(super) async fn ask_public_light(
        &self,
        app: &App,
        ask: impl FnOnce(&mut Calls, At, (&[Contact], &str), &mut Effects) -> Result<Value, Refused>,
    ) -> Result<Result<Value, Refused>, Unavailable> {
        self.ask_light(app, |calls, at, roster, out| {
            ask(calls, at, roster, out)
                .map(|answer| crate::heard::call::project(app, calls, answer))
        })
        .await
    }

    /// Read-only access to the rings book with zero cloning, roster construction, or serialization.
    pub(super) async fn read_rings<T>(
        &self,
        app: &App,
        read: impl FnOnce(&Rings) -> T,
    ) -> Result<T, Unavailable> {
        let mut held = self.books.lock().await;
        let books = Self::read(&mut held, app).await?;
        Ok(read(&books.rings))
    }

    /// Read-only access to the rings book with a lightweight `rings::World` (zero book cloning
    /// or JSON/key work) for read-only device/ring queries.
    pub(super) async fn read_rings_world<T>(
        &self,
        app: &App,
        read: impl FnOnce(&Rings, &rings::World<'_>) -> T,
    ) -> Result<T, Unavailable> {
        let mut held = self.books.lock().await;
        let books = Self::read(&mut held, app).await?;
        let directory = app.fleet.directory();
        let shelf = live::Shelf::of(app, None);
        let paired = |principal: &str| directory.can_receive(principal);
        let world = rings::World {
            profiles: &shelf,
            android: &[],
            opening: None,
            can_push_android: app.android.configured(),
            device_ok: &paired,
            host_id: &app.server_id,
            has_key: false,
            runs_tools: true,
            live_model: app.config.live_model,
            live_model_min_client: &app.config.live_model_min_client,
        };
        Ok(read(&books.rings, &world))
    }

    /// The books, read where they are kept when this is the first request since the Host
    /// started. A ring that rang when the Host stopped is given its timer again.
    pub(super) async fn read<'a>(
        held: &'a mut Option<Books>,
        app: &App,
    ) -> Result<&'a mut Books, RecordFailure> {
        if held.is_none() {
            let mut books: BTreeMap<String, Vec<Call>> = BTreeMap::new();
            // Load call history and ring state concurrently on cold start.
            let (calls, rings_kept) = tokio::join!(
                app.fleet.kept_rows::<Vec<Call>>(KIND),
                app.fleet.kept_all(RINGS),
            );
            // What cannot be read is no call: the phone starts a new one, and its own new
            // call is what is kept under that phone again. Until then it is counted
            // (`kept.rs`).
            let calls = calls.map_err(RecordFailure::Read)?;
            for (principal, calls) in calls.read {
                books.insert(principal, calls);
            }
            // And of the rings what can be read: the rest begins anew.
            let kept: HashMap<String, Vec<u8>> = rings_kept
                .map_err(RecordFailure::Read)?
                .into_iter()
                .collect();
            let read = |name: &str| -> Value {
                let kept = kept.get(name).map(|kept| serde_json::from_slice(kept));
                kept.and_then(Result::ok).unwrap_or(Value::Null)
            };
            let list = |name: &str| match read(name) {
                Value::Array(list) => list,
                _ => Vec::new(),
            };
            let rung = serde_json::from_value(read(RINGS_KEPT)).unwrap_or_default();
            let rings = Rings::kept(
                rung,
                list(AUDIT_KEPT),
                &read(SETTINGS_KEPT),
                list(VOIP_KEPT),
            );
            let mut rings = rings.with_prefs(list(PREFS_KEPT));
            // A live call that was joined under a Host before this one has no session now.
            let mut out = rings::Effects::default();
            if !rings.orphaned(&mut out).is_empty() {
                let kept = serde_json::to_vec(rings.rings()).unwrap_or_default();
                app.fleet
                    .keep(RINGS, RINGS_KEPT.to_string(), Some(kept))
                    .await
                    .map_err(RecordFailure::Write)?;
            }
            if let Some(ring) = rings.ringing() {
                timer(app, ring.expires_at);
            }
            *held = Some(Books {
                calls: Calls::kept(books),
                rings,
                taking: read(TAKING_KEPT).as_str().map(str::to_string),
                sessions: HashMap::new(),
                voices: HashSet::new(),
            });
        }
        held.as_mut().ok_or_else(|| {
            RecordFailure::Read(Unavailable::new("the calls could not be read".to_string()))
        })
    }

    async fn attach_opening(
        app: &App,
        rings: &mut Rings,
        originals: &mut HashMap<String, Value>,
        id: &str,
    ) -> Result<(), Unavailable> {
        if !rings.opening_records().any(|r| r.ring_id == id)
            && let Some(raw) = app.fleet.kept("opening_history", id.into()).await?
        {
            let ring: rings::Ring =
                serde_json::from_slice(&raw).map_err(|e| Unavailable::new(e.to_string()))?;
            originals.insert(id.into(), ring.opening.clone());
            rings.attach_opening(ring);
        }
        Ok(())
    }

    pub(super) async fn with_opening<T>(
        &self,
        app: &App,
        id: &str,
        ask: impl FnOnce(&mut Rings, &mut Calls, &With, (&mut rings::Effects, &mut Effects)) -> T,
    ) -> Result<T, Unavailable> {
        let (answer, pushes) = self.ask_rings_with(app, Some(id), false, true, ask).await?;
        self.push(app, pushes).await;
        Ok(answer)
    }

    async fn ask_rings<T>(
        &self,
        app: &App,
        opening_id: Option<&str>,
        ask: impl FnOnce(&mut Rings, &mut Calls, &With, (&mut rings::Effects, &mut Effects)) -> T,
    ) -> Result<(T, Vec<rings::Pushed>), RecordFailure> {
        self.ask_rings_with(app, opening_id, true, true, ask).await
    }

    /// One request on the rings. `ask` is given the rings, the calls an answer starts one
    /// in, what a request needs to know, and where to put what it does beside its answer.
    /// What it did is done before this answers: kept, told, noted; and the phones are told
    /// on the side, except of what `waited_for` picks: that push is handed back, for the
    /// one who placed a ring and waits to hear what became of it.
    async fn ask_rings_with<T>(
        &self,
        app: &App,
        opening_id: Option<&str>,
        need_roster: bool,
        need_world: bool,
        ask: impl FnOnce(&mut Rings, &mut Calls, &With, (&mut rings::Effects, &mut Effects)) -> T,
    ) -> Result<(T, Vec<rings::Pushed>), RecordFailure> {
        let mut held = self.books.lock().await;
        let books = Self::read(&mut held, app).await?;
        let mut rings = books.rings.clone();
        let mut archived = HashMap::new();
        if let Some(id) = opening_id {
            Self::attach_opening(app, &mut rings, &mut archived, id)
                .await
                .map_err(RecordFailure::Read)?;
        }
        let mut calls = books.calls.clone();
        let directory = app.fleet.directory();
        let roster = if need_roster {
            roster(&directory)
        } else {
            Vec::new()
        };
        let now_ms = app.clock.now_ms();
        let (mut out, mut of_calls) = (rings::Effects::default(), Effects::default());
        let shelf = live::Shelf::of(app, books.taking.clone());
        let stops = RefCell::new(Vec::new());
        // What the request is given lives no longer than the request: nothing of it waits
        // with what is done afterwards.
        let answer = {
            let androids = if need_world {
                live::androids(&directory)
            } else {
                Vec::new()
            };
            let paired = |principal: &str| directory.can_receive(principal);
            let evidence = generation::Evidence {
                root: &app.config.data_dir,
                directory: &directory,
            };
            let world = rings::World {
                profiles: &shelf,
                android: &androids,
                opening: need_world.then_some(&evidence),
                can_push_android: need_world && app.android.configured(),
                device_ok: &paired,
                host_id: &app.server_id,
                has_key: need_world && app.ears.key("openai").is_some(),
                runs_tools: true,
                live_model: app.config.live_model,
                live_model_min_client: &app.config.live_model_min_client,
            };
            let known = |agent_id: &str| -> Option<rings::Caller> {
                let member = member_by_agent_id(&directory, agent_id)?;
                let record = &member.record;
                Some(rings::Caller {
                    session: record.session.clone(),
                    persona: record.persona.clone(),
                    agent_id: record.agent_id.clone(),
                    muted: record.muted,
                    can_call: record.archived_at_ms.is_none() && record.deleted_at_ms.is_none(),
                })
            };
            let with = With {
                at: At {
                    now_ms,
                    host_id: &app.server_id,
                },
                roster: &roster,
                known: &known,
                new_id: &ids::hex(16),
                world,
                stops: &stops,
            };
            ask(&mut rings, &mut calls, &with, (&mut out, &mut of_calls))
        };
        let mut withdrawals = Vec::new();
        for event in of_calls
            .events
            .iter()
            .filter(|event| event["state"] == "ended")
        {
            let ended = &event["call_id"];
            if !rings.opening_records().any(|r| ended == &r.call_id)
                && let Some(id) = app
                    .fleet
                    .kept("opening_by_call", ended.as_str().unwrap_or("").into())
                    .await
                    .map_err(RecordFailure::Read)?
                && let Ok(id) = std::str::from_utf8(&id)
            {
                Self::attach_opening(app, &mut rings, &mut archived, id)
                    .await
                    .map_err(RecordFailure::Read)?;
            }
            let Some(ring) = rings.opening_records().find(|r| ended == &r.call_id) else {
                continue;
            };
            let id = ring.ring_id.clone();
            let session = ring.session.clone();
            let trace = ring.opening["intent"]["trace_id"].clone();
            let evidence = self
                .queue_row(app, &ring.opening)
                .await
                .map_err(RecordFailure::Read)?;
            let reason = format!("call_{}", event["reason"].as_str().unwrap_or("ended"));
            let first = generation::read(&app.config.data_dir);
            let generation = if first == generation::read(&app.config.data_dir) {
                first
            } else {
                Value::Null
            };
            let world = rings::opening::World {
                generation: &generation,
                now: now_ms,
                host: &app.server_id,
                fence: None,
                queue: &evidence,
                nonce: "",
                trace: "",
            };
            if let Some((_, fx)) = rings.change_opening(&id, now_ms, &mut out, |r, fx| {
                fx.announce = rings::opening::retire_current(&mut r.opening, &reason, &world, fx);
                if r.opening["call_ended_at"].is_null() {
                    r.opening["call_ended_at"] = event["ended_at"]
                        .as_i64()
                        .map_or(json!(now_ms), |t| json!(t));
                    fx.dirty = true;
                }
            }) && fx.takes_waiter(&evidence, &trace)
                && let Some(turn) = evidence["turn"].as_u64()
            {
                withdrawals.push((session, turn, reason));
            }
        }
        // The group call, its answered ring and the listen-first opening are
        // one fact to a recovering phone. Persist them before publishing either.
        let mut rows = Vec::new();
        let taking = shelf.to_keep();
        if let Some(taking) = &taking {
            rows.push((
                RINGS,
                TAKING_KEPT.to_string(),
                serde_json::to_vec(taking)
                    .map_err(|e| RecordFailure::Write(Unavailable::new(e.to_string())))?,
            ));
        }
        for principal in &of_calls.changed {
            rows.push((
                KIND,
                principal.clone(),
                serde_json::to_vec(calls.of(principal))
                    .map_err(|e| RecordFailure::Write(Unavailable::new(e.to_string())))?,
            ));
        }
        let write_err =
            |e: serde_json::Error| RecordFailure::Write(Unavailable::new(e.to_string()));
        if out.changed.rings {
            rows.push((
                RINGS,
                RINGS_KEPT.to_string(),
                serde_json::to_vec(rings.rings()).map_err(write_err)?,
            ));
        }
        if out.changed.audit {
            rows.push((
                RINGS,
                AUDIT_KEPT.to_string(),
                serde_json::to_vec(rings.audit()).map_err(write_err)?,
            ));
        }
        if out.changed.settings {
            rows.push((
                RINGS,
                SETTINGS_KEPT.to_string(),
                serde_json::to_vec(&rings.settings()).map_err(write_err)?,
            ));
        }
        if out.changed.voip {
            rows.push((
                RINGS,
                VOIP_KEPT.to_string(),
                serde_json::to_vec(rings.voip()).map_err(write_err)?,
            ));
        }
        if out.changed.prefs {
            rows.push((
                RINGS,
                PREFS_KEPT.to_string(),
                serde_json::to_vec(rings.prefs()).map_err(write_err)?,
            ));
        }
        let mut opening_changed = false;
        // A clip may be synthesized after the opening changes. Keep a trace
        // index with the state change, so the voice worker needs one lookup.
        if out.changed.rings {
            for ring in rings.opening_records() {
                let previous = books
                    .rings
                    .rings()
                    .iter()
                    .find(|r| r.ring_id == ring.ring_id)
                    .map(|r| &r.opening)
                    .or_else(|| archived.get(&ring.ring_id));
                if previous == Some(&ring.opening) {
                    continue;
                }
                if ring.opening["retired"].is_null()
                    && matches!(
                        ring.opening["intent"]["state"].as_str(),
                        Some("admitted" | "intended")
                    )
                {
                    opening_changed = true;
                }
                if let Some(entries) = ring.opening["clip_bindings"].as_array() {
                    for entry in entries {
                        let binding: rings::binding::Binding =
                            serde_json::from_value(entry.clone()).map_err(|e| {
                                RecordFailure::Write(Unavailable::new(e.to_string()))
                            })?;
                        if let Some(key) = rings::binding::key(&ring.agent_id, binding.turn_id) {
                            rows.push((
                                "opening_by_turn",
                                key,
                                binding.audio(&ring.opening).to_string().into_bytes(),
                            ));
                        }
                    }
                }
            }
            // The bounded ring trail can evict a call whose opening token is
            // still on a phone. Keep the opening for a later owner replay.
            for dropped in books.rings.rings().iter().filter(|old| {
                !old.opening.is_null() && !rings.rings().iter().any(|r| r.ring_id == old.ring_id)
            }) {
                if let Some(token) = dropped.opening["token"].as_str().filter(|s| !s.is_empty()) {
                    opening_changed = true;
                    rows.push((
                        "opening_by_token",
                        token.into(),
                        dropped.ring_id.as_bytes().to_vec(),
                    ));
                    rows.push((
                        "opening_by_call",
                        dropped.call_id.clone(),
                        dropped.ring_id.as_bytes().to_vec(),
                    ));
                    rows.push((
                        "opening_history",
                        dropped.ring_id.clone(),
                        serde_json::to_vec(dropped)
                            .map_err(|e| RecordFailure::Write(Unavailable::new(e.to_string())))?,
                    ));
                }
            }
        }
        for ring in rings.detach_openings() {
            if archived.get(&ring.ring_id) != Some(&ring.opening) {
                if ring.opening["retired"].is_null()
                    && matches!(
                        ring.opening["intent"]["state"].as_str(),
                        Some("admitted" | "intended")
                    )
                {
                    opening_changed = true;
                }
                rows.push((
                    "opening_history",
                    ring.ring_id.clone(),
                    serde_json::to_vec(&ring)
                        .map_err(|e| RecordFailure::Write(Unavailable::new(e.to_string())))?,
                ));
            }
        }
        if !rows.is_empty() {
            app.fleet
                .keep_together(rows)
                .await
                .map_err(RecordFailure::Write)?;
        }
        if out.changed.rings {
            self.bump_rings_generation();
        }
        if opening_changed {
            self.openings_recovered.store(false, Ordering::Release);
        }
        books.calls = calls;
        books.rings = rings;
        if let Some(taking) = taking {
            books.taking = Some(taking);
        }
        for (call_id, reason) in stops.into_inner() {
            if let Some(running) = books.sessions.get(&call_id) {
                running.stop(&reason);
            }
        }
        for (session, turn, reason) in withdrawals {
            if let Some(member) = directory.by_session(&session) {
                let _ = member
                    .agent
                    .withdraw(clarp_kernel::turn::TurnId(turn), reason)
                    .await
                    .map_err(RecordFailure::Write)?;
            }
        }
        for event in of_calls.events {
            app.hub.publish(event, now_ms);
        }
        for event in out.events {
            app.hub.publish(event, now_ms);
        }
        drop(held);
        let mut notices: Vec<(String, String, String)> =
            Vec::with_capacity(of_calls.notices.len() + out.notices.len());
        for notice in of_calls.notices {
            notices.push((notice.agent_id, notice.id, notice.text));
        }
        for notice in out.notices {
            notices.push((notice.agent_id, notice.id, notice.text));
        }
        if notices.len() == 1 {
            if let Some((agent_id, id, text)) = notices.into_iter().next() {
                note(&directory, &agent_id, &id, text).await;
            }
        } else if notices.len() > 1 {
            futures_util::future::join_all(notices.into_iter().map(|(agent_id, id, text)| {
                let directory = std::sync::Arc::clone(&directory);
                async move {
                    note(&directory, &agent_id, &id, text).await;
                }
            }))
            .await;
        }
        Ok((answer, out.pushes))
    }

}
