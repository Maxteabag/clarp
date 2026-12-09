use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::Duration;

use clarp_kernel::calls::{Asker, At, Call, Calls, Contact, Effects, Refused};
use clarp_kernel::rings::{self, Rings};
use serde_json::{Value, json};

use super::{
    AUDIT_KEPT, Books, Desk, KIND, PREFS_KEPT, PUSH_WAIT, Placing, RINGS, RINGS_KEPT,
    SETTINGS_KEPT, TAKING_KEPT, TIMER_SLACK, VOIP_KEPT, WAIT_KEPT_MS, With, generation, live,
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

    /// The owner's phones are told of what became of rings, on the side.
    async fn push(&self, app: &App, pushes: Vec<rings::Pushed>) {
        if pushes.is_empty() {
            return;
        }
        let (show_reason, without) = self.alerted().await;
        for pushed in pushes {
            app.pusher.rung(crate::pusher::Rung {
                live_rows: crate::pusher::live_rows(&app.fleet.directory(), &without, &pushed.ring),
                ring: pushed.ring,
                kind: pushed.kind,
                show_reason,
                without: without.clone(),
                calls: Vec::new(),
                calls_asked: false,
            });
        }
    }

    /// How the alert of a ring is sent: whether a locked phone may show why the agent calls,
    /// and the phones that are left out of it, having switched rings off for themselves.
    async fn alerted(&self) -> (bool, Vec<String>) {
        let held = self.books.lock().await;
        let rings = held.as_ref().map(|books| &books.rings);
        rings.map_or((false, Vec::new()), |rings| {
            (rings.shows_reason(), rings.switched_off())
        })
    }

    /// Whether the call is up now. Nothing is changed by asking; a call that cannot be read
    /// counts as over.
    pub(crate) async fn is_up(&self, app: &App, call_id: &str) -> bool {
        let mut held = self.books.lock().await;
        let Ok(books) = Self::read(&mut held, app).await else {
            return false;
        };
        books
            .calls
            .record(call_id)
            .is_some_and(|(_, call)| call.is_live())
    }

    /// A request on the rings that places none: asked, done, and the phones told on the side.
    pub async fn rings<T>(
        &self,
        app: &App,
        ask: impl FnOnce(&mut Rings, &mut Calls, &With, (&mut rings::Effects, &mut Effects)) -> T,
    ) -> Result<T, Unavailable> {
        let (answer, pushes) = self.ask_rings(app, None, ask).await?;
        self.push(app, pushes).await;
        Ok(answer)
    }

    pub(super) async fn rings_light<T>(
        &self,
        app: &App,
        ask: impl FnOnce(&mut Rings, &mut Calls, &With, (&mut rings::Effects, &mut Effects)) -> T,
    ) -> Result<T, Unavailable> {
        let (answer, pushes) = self.ask_rings_with(app, None, false, true, ask).await?;
        self.push(app, pushes).await;
        Ok(answer)
    }

    /// An agent rings its owner (`POST /calls/ring`, `clarp-admin call ring`). `turn_agent_id`
    /// is the agent whose turn asks, which rings as itself only; empty for the owner's own
    /// tools, which name the agent. The ring is admitted, its opening line is voiced in the
    /// agent's own voice, and then it rings: the phones are pushed and the one who asked is
    /// told what became of that. A ring held as a live voice call is placed in the moment it
    /// is admitted, with nothing voiced: its opening is the voice's own.
    pub async fn ring(
        &self,
        app: &App,
        turn_agent_id: &str,
        said: &Value,
    ) -> Result<Result<Value, Refused>, Unavailable> {
        let _one_at_a_time = self.placing.lock().await;
        let voip = crate::direct::key(&crate::owner::OwnerFile::new(
            app.config.speech_keys.clone(),
        ))
        .is_some();
        let (agent, reason, line) = (
            text(said, "agent"),
            text(said, "reason"),
            text(said, "opening_line"),
        );
        // A live ring is spoken by a voice in the cloud: one of an agent whose words stay off
        // the cloud (`cloud_speech` off) is not placed.
        if said["conversation_mode"] == "live" {
            let directory = app.fleet.directory();
            let kept_off = [turn_agent_id, agent.as_str()]
                .iter()
                .filter_map(|named| directory.named(named))
                .any(|member| !member.record.speaks_to_cloud());
            if kept_off {
                return Ok(Err(Refused {
                    status: 409,
                    body: json!({ "ok": false, "error": live::CLOUD_SPEECH_OFF }),
                }));
            }
        }
        let asked = rings::Asked {
            turn_agent_id,
            agent: &agent,
            reason: &reason,
            opening_line: &line,
            conversation_mode: &said["conversation_mode"],
            event_context: &said["event_context"],
            opening_mode: said.get("opening_mode"),
        };
        let admitted = self.ask_rings(app, None, |rings, _, with, (out, _)| {
            let now = with.at.now_ms;
            let admission = rings.admit(&asked, with.people(), &with.world, now, out)?;
            Ok(match admission {
                rings::Admission::Again(answer) => Placing::Told(answer),
                // A live ring's opening is its voice's own: it is placed at once.
                rings::Admission::Place(admitted) if admitted.is_live() => {
                    let admitted = if voip {
                        rings.for_voip(admitted, &with.world)
                    } else {
                        admitted
                    };
                    let ring = rings.place(admitted, "", with.new_id, now, out);
                    Placing::Placed(Box::new(live::placed(rings, ring, &with.world)))
                }
                rings::Admission::Place(admitted) => Placing::ToVoice(admitted),
            })
        });
        let (admitted, pushes) = admitted.await?;
        let (placed, pushes) = match admitted {
            Ok(Placing::Placed(placed)) => (*placed, pushes),
            Ok(Placing::ToVoice(admitted)) => {
                // What else the request did is told as ever (an older ring missed by now).
                self.push(app, pushes).await;
                // Said in the agent's own voice now, so that answering plays it at once.
                // When nothing here can say it, the ring rings all the same and the phone
                // shows the line.
                let voiced = match app.member(&admitted.caller().session) {
                    Some(member) => {
                        let said = app
                            .mouth
                            .said_outside_a_turn(&member.record, admitted.opening());
                        said.await
                    }
                    None => None,
                };
                let voiced = voiced.map_or_else(String::new, |name| format!("/audio/{name}"));
                let placed = self.ask_rings(app, None, |rings, _, with, (out, _)| {
                    let now = with.at.now_ms;
                    let admitted = if voip {
                        rings.for_voip(admitted, &with.world)
                    } else {
                        admitted
                    };
                    let ring = rings.place(admitted, &voiced, with.new_id, now, out);
                    live::placed(rings, ring, &with.world)
                });
                placed.await?
            }
            Ok(Placing::Told(answer)) => {
                self.push(app, pushes).await;
                return Ok(Ok(answer));
            }
            Err(refused) => {
                self.push(app, pushes).await;
                return Ok(Err(refused));
            }
        };
        timer(app, placed.ring.expires_at);
        let delivery = self.rang(app, &placed, pushes).await;
        Ok(Ok(Rings::rung(&placed.ring, delivery, app.clock.now_ms())))
    }

    /// A ring that was placed is pushed to the phones, and what became of that is what the
    /// one who rang is told (`delivery`): as an incoming call to the phones that left a token
    /// for one, where this Host has a key at the push service; and as an alert where that
    /// reached no phone, never for a ring held as a live voice call.
    async fn rang(&self, app: &App, placed: &live::Placed, pushes: Vec<rings::Pushed>) -> Value {
        let (show_reason, without) = self.alerted().await;
        let mut rang = None;
        let mut still_going = false;
        for pushed in pushes {
            let begins = pushed.kind == "ring" && pushed.ring.ring_id == placed.ring.ring_id;
            let rung = crate::pusher::Rung {
                live_rows: crate::pusher::live_rows(&app.fleet.directory(), &without, &pushed.ring),
                ring: pushed.ring,
                kind: pushed.kind,
                show_reason,
                without: without.clone(),
                calls: Vec::new(),
                calls_asked: false,
            };
            if !begins {
                app.pusher.rung(rung);
                continue;
            }
            let (calls, calls_asked) = (placed.calls.clone(), placed.calls_asked);
            let told = app.pusher.rung_and_told(crate::pusher::Rung {
                calls,
                calls_asked,
                ..rung
            });
            match tokio::time::timeout(PUSH_WAIT, told).await {
                Ok(Ok(told)) => rang = Some(told),
                // The pusher is gone with the Host; nothing was sent.
                Ok(Err(_)) => {}
                // A push service that takes its time: the ring rings, and the one who rang
                // is not kept waiting for the count.
                Err(_) => still_going = true,
            }
        }
        let live = !placed.ring.conversation_mode.is_empty();
        let mut delivery = rang.unwrap_or_default().told();
        if delivery.get("voip").is_none() {
            delivery["voip"] = json!({ "enabled": false, "sent": 0, "failed": 0 });
        }
        if placed.android > 0 {
            delivery["fcm_live"] = json!({ "pending": placed.android });
        }
        if still_going {
            if !live && let Some(counted) = delivery.as_object_mut() {
                let relay = crate::pusher::Counted {
                    enabled: !app.config.push_relay.is_empty(),
                    ..crate::pusher::Counted::default()
                };
                if let Value::Object(relay) = relay.told() {
                    counted.extend(relay);
                }
            }
            delivery["pending"] = json!(true);
        }
        delivery
    }

    /// Where a message that carries a call goes: the session of the agent that takes it,
    /// and everybody of the call who can take speech. `Err` is what the sender is told
    /// instead (the call is over, nobody can take speech).
    pub async fn route(
        &self,
        app: &App,
        (caller, call_id, session): (&str, &str, &str),
    ) -> Result<Result<(String, Vec<String>), Refused>, Unavailable> {
        let asker = Asker {
            caller,
            call_id,
            ..Asker::default()
        };
        let routed = self
            .ask_light(app, |calls, at, _, out| {
                calls.route(asker, session, at, out)
            })
            .await?;
        Ok(routed.map(|routed| {
            let reachable = routed["reachable"].as_array();
            let reachable = reachable.map(|all| all.iter().filter_map(Value::as_str));
            let reachable = reachable.map(|all| all.map(str::to_string).collect());
            let session = routed["session"].as_str().unwrap_or("").to_string();
            (session, reachable.unwrap_or_default())
        }))
    }

    /// A message of a call went to this agent by another way than the call's own: the
    /// router of spoken messages found it. The agent takes the floor.
    pub async fn routed(
        &self,
        app: &App,
        (caller, call_id, session): (&str, &str, &str),
    ) -> Result<(), Unavailable> {
        let asker = Asker {
            caller,
            call_id,
            ..Asker::default()
        };
        self.ask_light(app, |calls, at, _, out| {
            calls.routed(asker, session, at, out)
        })
        .await
    }
}

impl Desk {
    /// The ring a call of an agent's tool placed and waits for, when it placed one.
    pub fn waited_for(&self, tool_call: &str) -> Option<String> {
        let waits = self.waited_for.lock().ok()?;
        waits.get(tool_call).map(|(ring_id, _)| ring_id.clone())
    }

    /// A call of an agent's tool waits for this ring, from now on.
    pub fn wait_for(&self, tool_call: &str, ring_id: &str, now_ms: i64) {
        if let Ok(mut waits) = self.waited_for.lock() {
            waits.retain(|_, (_, since)| now_ms - *since < WAIT_KEPT_MS);
            waits.insert(tool_call.to_string(), (ring_id.to_string(), now_ms));
        }
    }

    /// The call of the tool has its answer: it waits no more.
    pub fn waited(&self, tool_call: &str) {
        if let Ok(mut waits) = self.waited_for.lock() {
            waits.remove(tool_call);
        }
    }
}

/// A quiet word in an agent's conversation about its call or its ring, written once.
async fn note(directory: &Directory, agent_id: &str, id: &str, text: String) {
    if let Some(member) = member_by_agent_id(directory, agent_id) {
        let _ = member.agent.note(format!("call:{id}"), text).await;
    }
}

/// The Host has started: what it kept of calls and rings is read now. A ring that rang when
/// the Host stopped is given its timer again; one that is overdue by now is missed now.
pub fn resume(app: &App) {
    tokio::spawn(look_at_rings(
        app.clone(),
        Duration::ZERO,
        tokio::time::sleep,
    ));
}

/// When a ring is overdue, the apps, the phones and the agent are told.
fn timer(app: &App, expires_at: i64) {
    let left = u64::try_from(expires_at.saturating_sub(app.clock.now_ms())).unwrap_or(0);
    let after = Duration::from_millis(left) + TIMER_SLACK;
    tokio::spawn(look_at_rings(app.clone(), after, tokio::time::sleep));
}

/// A failed timer keeps its obligation. Space retries so an unavailable store can recover.
pub(super) async fn look_at_rings<F: std::future::Future<Output = ()>>(
    app: App,
    mut after: Duration,
    mut sleep: impl FnMut(Duration) -> F,
) {
    loop {
        if !after.is_zero() {
            sleep(after).await;
        }
        match app
            .calls
            .ask_rings_with(&app, None, false, true, |rings, _, with, (out, _)| {
                rings.timer(with.at.now_ms, out)
            })
            .await
        {
            Ok((_, pushes)) => {
                app.calls.push(&app, pushes).await;
                return;
            }
            Err(why) => why.report(&app.fleet, RINGS),
        }
        // Each due ring retains its own retry. One second gives the store time to recover
        // while keeping the missed-call notification prompt once it does.
        after = Duration::from_secs(1);
    }
}

/// How many of the newest things of each agent's conversation are looked at for what was
/// said in a call: more than the header quotes of all of them together.
const LOOKED_AT: usize = 40;

impl Desk {
    /// What the agent of this session is told of its call with a turn that starts now: who
    /// else is in it, and what was said since it last spoke. Empty when no call's latest
    /// utterance went to it, or not lately.
    pub async fn header(&self, app: &App, session: &str) -> String {
        use clarp_actor::conversation::Which;
        use clarp_kernel::calls::Said;
        use clarp_speech::markup;

        let now_ms = app.clock.now_ms();
        let (call, opening) = {
            let mut held = self.books.lock().await;
            let Ok(books) = Self::read(&mut held, app).await else {
                return String::new();
            };
            let Some(call) = books.calls.turn_of(session, now_ms).cloned() else {
                return String::new();
            };
            let opening = books
                .rings
                .rings()
                .iter()
                .find(|r| r.call_id == call.call_id && !r.opening.is_null())
                .and_then(|r| r.opening["state"].as_str())
                .map(str::to_owned);
            (call, opening)
        };
        // What was said in the call's agents' conversations since it began, by people and
        // by the agents at the end of their turns, as a reader sees it, the oldest first.
        let directory = app.fleet.directory();
        let targets: Vec<(&str, &crate::fleet::Member)> = call
            .participants
            .iter()
            .filter_map(|part| {
                let member = member_by_agent_id(&directory, &part.agent_id)?;
                // What an agent bound to a model provider of its own said goes to no other agent's
                // model: only that agent itself is told it.
                if member.record.bound() && member.record.session != session {
                    return None;
                }
                Some((part.agent_id.as_str(), member.as_ref()))
            })
            .collect();
        let pages = futures_util::future::join_all(
            targets
                .iter()
                .map(|(_, member)| member.agent.tail(LOOKED_AT, Which::WithoutAutomated)),
        )
        .await;
        let mut said: Vec<(i64, usize, String, bool, String)> = Vec::new();
        for ((agent_id, _), page) in targets.into_iter().zip(pages) {
            let Ok(page) = page else {
                continue;
            };
            for (at, by_user, text) in said_in_the_call(&page.entries, call.started_at) {
                let text = markup::clean_for_display(text, true);
                if !text.is_empty() {
                    said.push((at, said.len(), agent_id.to_owned(), by_user, text));
                }
            }
        }
        said.sort_by_key(|(at, place, ..)| (*at, *place));
        let said: Vec<Said> = said
            .iter()
            .map(|(_, _, agent_id, by_user, text)| Said {
                agent_id,
                by_user: *by_user,
                text,
            })
            .collect();
        call.header_with_opening(session, &said, opening.as_deref())
    }
}

/// What an agent's rows say was said in a call since it began, in their order: each with its
/// time, whether the user said it, and its words. The user's own words (sent by them, or carried
/// by the Oracle) are the user's. An answer is the agent's when it was said in the call: in a
/// turn the user began, after the user's words joined a turn of another origin (they are spoken
/// from then on, to the turn's end), or as the opening line of a call the agent placed. Another
/// agent's message, a goal's wake, a scheduled prompt or the Host's own prompt is no one in the
/// call, and what the agent answered them before the user joined was never said in it: it is
/// not quoted, nor counted as the agent having spoken (issues 732, 734, 735).
pub(super) fn said_in_the_call(
    rows: &[clarp_actor::conversation::Versioned],
    since_ms: i64,
) -> Vec<(i64, bool, &str)> {
    use clarp_kernel::conversation::Entry;
    let mut said = Vec::new();
    // The user's words are in the turn that runs: what the agent answers is said in the call
    // until that turn ends.
    let mut answering = false;
    for row in rows {
        if row.ts_ms >= since_ms && !row.live {
            match &row.entry {
                Entry::Message(message) if message.origin.is_user_send() => {
                    answering = true;
                    said.push((row.ts_ms, true, message.text.as_str()));
                }
                // A reply the agents' turn wrote for another agent while the conversation fork
                // answered the user is the agents', whatever the fork read: never said in the call.
                Entry::Reply(reply)
                    if !row.commentary
                        && ((answering && row.coordination.is_none())
                            || reply.origin.is_user_send()
                            || opening_line(reply)) =>
                {
                    said.push((row.ts_ms, false, reply.text.as_str()));
                }
                _ => {}
            }
        }
        if row.turn.is_some() {
            answering = false;
        }
    }
    said
}

/// The opening line of a call the agent placed: its answer in the turn the Host began with the
/// call's opening, of origin `automation` under the opening's trace.
fn opening_line(reply: &clarp_kernel::conversation::Reply) -> bool {
    matches!(&reply.origin, clarp_kernel::turn::Origin::Trigger { name } if name == "automation")
        && reply
            .trace_id
            .as_deref()
            .is_some_and(|trace| trace.starts_with(clarp_kernel::calls::OPENING_TRACE))
}

