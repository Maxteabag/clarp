//! Calls at the Host's edge: the record of a hands-free conversation with several agents.
//!
//! The rules are in [`clarp_kernel::calls`]. Here is where they are asked: by an app's
//! buttons (`POST /calls`, `/calls/add`, ...), by a message that carries its call
//! (`call_id` of a send), and by an agent's own tool. One request at a time: the calls are
//! read where the fleet keeps them when the first one comes, each phone's calls are kept
//! again when they changed, the apps are told of each change (`group-call`), and the agents
//! a change concerns find a quiet word about it in their conversations.
//!
//! The routes answer as the Python Host's do (`server/lib/routes/calls.py`,
//! `docs/group-calls.md`): the same statuses, bodies and words.
//!
//! And rings: an agent calls its owner ([`clarp_kernel::rings`], `docs/agent-rings.md`). The
//! phone shows an incoming call; answering starts a call with that agent, whose opening
//! line, voiced when the ring was placed, is heard first. A ring and the call it becomes
//! are one desk's, because an answer changes both.
//!
//! A ring may be held as a live voice call, and the owner may call an agent so: that is
//! [`live`], on the same desk and under the same lock.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use clarp_kernel::calls::{ADMINISTRATOR, Asker, At, Call, Calls, Contact, Effects, Refused};
use clarp_kernel::rings::{self, Rings};
use serde_json::{Value, json};

use crate::agent::Unavailable;
use crate::edge::{ApiError, App, Principal};
use crate::fleet::Directory;
use crate::ids;
use crate::pairing::Scope;
use crate::unkept::RecordFailure;

/// What this desk keeps, declared once (`kept.rs`: the registry walks it at every start).
pub(crate) const KEPT: &[crate::kept::Kind] = &[
    crate::kept::Kind::rows(
        KIND,
        crate::kept::Key::Plain,
        crate::kept::fits::<Vec<Call>>,
    ),
    crate::kept::Kind::book(RINGS, crate::kept::Key::Plain, crate::kept::json),
    // The ring's id, as text.
    crate::kept::Kind::book(
        "opening_by_call",
        crate::kept::Key::Plain,
        crate::kept::text,
    ),
    crate::kept::Kind::rows(
        "opening_history",
        crate::kept::Key::Plain,
        crate::kept::fits::<rings::Ring>,
    ),
];

pub mod generation;
pub mod live;
pub mod opening;
pub mod opening_launch;
pub(crate) mod tools;
mod transcript;

pub(crate) use live::{Voice, dial, dial_at};

/// What became of a request to ring, under the desk's lock.
enum Placing {
    /// It is answered already: the ring its event rang before.
    Told(Value),
    /// A ring held as a live voice call: placed, with nothing voiced.
    Placed(Box<live::Placed>),
    /// An ordinary ring: its line is voiced, and then it is placed.
    ToVoice(rings::Admitted),
}

/// The kind of thing a phone's calls are, among what is left with the fleet.
const KIND: &str = "call";

/// What a phone without full scope is told.
const FULL_ONLY: &str = "Group calls require full-device authentication";

/// The kind of thing the rings are, and the names their parts are kept under.
const RINGS: &str = "ring";
const RINGS_KEPT: &str = "rings";
const AUDIT_KEPT: &str = "audit";
const SETTINGS_KEPT: &str = "settings";
const VOIP_KEPT: &str = "voip";
/// The phones that switched rings off for themselves, and the agents known to take the
/// user's calls live.
const PREFS_KEPT: &str = "prefs";
const TAKING_KEPT: &str = "taking";

/// How long after a ring is overdue its timer looks: by then it is overdue for certain.
const TIMER_SLACK: Duration = Duration::from_millis(500);
/// How long the one who placed a ring waits to hear what became of its push. The ring
/// rings either way.
const PUSH_WAIT: Duration = Duration::from_secs(25);

/// The calls and the rings of this Host.
struct Books {
    calls: Calls,
    rings: Rings,
    /// The agents known to take the user's calls live, as it is kept.
    taking: Option<String>,
    /// The sessions of the live calls that run now, by their call: how each is stopped.
    sessions: HashMap<String, live::Running>,
    /// The phones that hold a live call's socket now: one each.
    voices: HashSet<String>,
}

/// The desk of calls and rings. Its books are `None` until they were read where they are
/// kept.
/// The openings whose clip waits for its agent, by the agent's id: each ring, the kind of clip
/// and the admission it waits on.
type Unbound =
    std::collections::BTreeMap<String, Vec<(String, clarp_kernel::rings::binding::Kind, String)>>;

#[derive(Default)]
pub struct Desk {
    opening_turn: tokio::sync::Mutex<()>,
    /// The openings whose clip could not be bound at the start because their agent did not
    /// answer, by the agent's id: each ring and the admission it waits on. Recovered when that
    /// agent next hands a line over (`voice/held.rs`).
    unbound: tokio::sync::Mutex<Unbound>,
    tool_slots: std::sync::Mutex<HashMap<String, std::sync::Weak<tokio::sync::Mutex<()>>>>,
    books: tokio::sync::Mutex<Option<Books>>,
    /// Monotonic generation bumped whenever `books.rings` mutates, enabling lock-free steady-state
    /// live-voice audio frames when `books.rings` is unchanged since last verified.
    rings_generation: AtomicU64,
    /// Set once `recover_openings` confirms no pending unretired openings exist; cleared whenever
    /// an opening is written to `opening_history` or enters `admitted`/`intended`.
    openings_recovered: AtomicBool,
    /// Cached `live::Shelf::taking` scan keyed by `DirStamp` + per-profile `FileStamp`s.
    taking_cache: std::sync::Mutex<Option<live::CachedTaking>>,
    /// One ring is placed at a time: from the moment it is admitted until it rings, while
    /// its opening line is voiced. Reading and answering wait for nobody's voice.
    placing: tokio::sync::Mutex<()>,
    /// The rings whose agents wait to hear how they ended (`clarp-admin call ring --wait`):
    /// by the call of the tool that placed each, with the moment it was called.
    waited_for: std::sync::Mutex<HashMap<String, (String, i64)>>,
}

/// How long a tool that waits for its ring is remembered when it never asks again.
const WAIT_KEPT_MS: i64 = 5 * 60 * 1000;

/// What a request on the rings is given beside the books: the moment, the agents a name
/// may mean, any agent by its id, and a new id.
pub struct With<'a> {
    pub at: At<'a>,
    pub roster: &'a [Contact],
    pub known: &'a dyn Fn(&str) -> Option<rings::Caller>,
    pub new_id: &'a str,
    /// What of the Host a ring held as a live voice call is admitted and held by.
    pub world: rings::World<'a>,
    /// The live calls a request ended on their rings: their sessions are stopped before the
    /// books are let go of, so that a call is never retired and its session not told.
    pub stops: &'a RefCell<Vec<(String, String)>>,
}

impl With<'_> {
    fn people(&self) -> rings::People<'_> {
        rings::People {
            roster: self.roster,
            known: self.known,
        }
    }
}

pub(super) fn member_by_agent_id<'a>(
    directory: &'a Directory,
    agent_id: &str,
) -> Option<&'a std::sync::Arc<crate::fleet::Member>> {
    if let Some(member) = directory
        .named(agent_id)
        .filter(|member| member.record.agent_id == agent_id)
    {
        return Some(member);
    }
    directory
        .members
        .iter()
        .find(|member| member.record.agent_id == agent_id)
}

/// The agents that may be asked into a call: the ones an app shows as contacts.
fn roster(directory: &Directory) -> Vec<Contact> {
    let shown = directory
        .members
        .iter()
        .map(|member| &member.record)
        .filter(|record| record.archived_at_ms.is_none());
    shown
        .map(|record| Contact {
            session: record.session.clone(),
            agent_id: record.agent_id.clone(),
            persona: record.persona.clone(),
            helper: record.is_helper(),
        })
        .collect()
}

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

    async fn ask_public_light(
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
    async fn read_rings<T>(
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
    async fn read<'a>(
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

    async fn with_opening<T>(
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
async fn look_at_rings<F: std::future::Future<Output = ()>>(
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
fn said_in_the_call(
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

/// Who asks, as the calls know a caller: a phone by its id, or the administrator. A phone
/// that may only read and send has no call.
pub fn caller(principal: &Principal) -> Result<String, ApiError> {
    match principal {
        Principal::Administrator => Ok(ADMINISTRATOR.to_string()),
        Principal::Tools => {
            eprintln!("clarp-host: agent token accessed call route");
            Ok(ADMINISTRATOR.to_string())
        }
        Principal::Device {
            device_id,
            scope: Scope::Full,
        } => Ok(device_id.clone()),
        Principal::Device { .. } => Err(ApiError::new(StatusCode::UNAUTHORIZED, FULL_ONLY)),
    }
}

fn answered(asked: Result<Result<Value, Refused>, Unavailable>) -> Response {
    match asked {
        Ok(Ok(answer)) => Json(answer).into_response(),
        Ok(Err(refused)) => {
            let status = StatusCode::from_u16(refused.status).unwrap_or(StatusCode::CONFLICT);
            (status, Json(refused.body)).into_response()
        }
        Err(unavailable) => ApiError::from(unavailable).into_response(),
    }
}

/// A field as the text the Python Host makes of it (`str(value or "")`).
fn text(said: &Value, key: &str) -> String {
    match &said[key] {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

/// The agent a change is made by, when the request names one this Host has: its session.
fn by(app: &App, said: &Value) -> String {
    let named = text(said, "by");
    let directory = app.fleet.directory();
    let member = directory.named(named.trim());
    member.map_or_else(String::new, |member| member.record.session.clone())
}

/// What a request says. Nothing at all is an empty object, as on the Python Host; what is
/// no object is told so by whoever asks for one.
fn body(bytes: &Bytes) -> Value {
    if bytes.is_empty() {
        return json!({});
    }
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

/// `GET /calls`: the call that is up for the phone that asks, or none. The administrator
/// may name the phone (`?principal=`).
async fn snapshot(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(asked): Query<HashMap<String, String>>,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let named = match caller.as_str() {
        ADMINISTRATOR => asked.get("principal").cloned().unwrap_or_default(),
        _ => String::new(),
    };
    let asker = Asker {
        caller: &caller,
        principal: &named,
        ..Asker::default()
    };
    let desk = app.calls.clone();
    answered(
        desk.ask_public_light(&app, |calls, at, _, out| calls.snapshot(asker, at, out))
            .await,
    )
}

/// `POST /calls` with `{agents: [...], request_id?, principal?, by?}`: a call with one to
/// eight agents; the first has the floor.
async fn start(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let said = body(&bytes);
    if said.get("mode").is_some_and(|mode| mode != "normal") {
        return ApiError::new(StatusCode::BAD_REQUEST, "mode_not_supported_here").into_response();
    }
    let Some(agents) = said["agents"].as_array() else {
        return ApiError::new(StatusCode::BAD_REQUEST, "agents must be a list").into_response();
    };
    let agents: Vec<String> = agents
        .iter()
        .map(|agent| match agent {
            Value::String(name) => name.clone(),
            Value::Number(number) => number.to_string(),
            _ => String::new(),
        })
        .collect();
    let (request_id, named, by) = (
        text(&said, "request_id"),
        text(&said, "principal"),
        by(&app, &said),
    );
    let asker = Asker {
        caller: &caller,
        principal: &named,
        by: &by,
        ..Asker::default()
    };
    let desk = app.calls.clone();
    let asked = desk.ask_public(&app, |calls, at, with, out| {
        calls.start(asker, (&agents, &request_id, None), with, at, out)
    });
    answered(asked.await)
}

/// `POST /calls/<action>` with `{agent, call_id?, principal?, by?}`: add, remove, hold,
/// resume, switch to or transfer to one agent; and `POST /calls/end`.
async fn change(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    action: String,
    bytes: Bytes,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let said = body(&bytes);
    if !said.is_object() {
        return ApiError::new(StatusCode::BAD_REQUEST, "bad json").into_response();
    }
    let (call_id, named, by) = (
        text(&said, "call_id"),
        text(&said, "principal"),
        by(&app, &said),
    );
    let agent = text(&said, "agent");
    let asker = Asker {
        caller: &caller,
        call_id: &call_id,
        principal: &named,
        by: &by,
    };
    let desk = app.calls.clone();
    let asked = if action == "end" {
        desk.ask_public_light(&app, |calls, at, _, out| calls.end(asker, at, out))
            .await
    } else {
        desk.ask_public(&app, |calls, at, (roster, _), out| {
            calls.change(asker, (action.as_str(), &agent), roster, at, out)
        })
        .await
    };
    answered(asked)
}

// ---- rings ---------------------------------------------------------------------------------

/// Who asks about a ring, and what the request says: an object, or the refusal.
fn ring_asked(principal: &Principal, bytes: &Bytes) -> Result<(String, Value), ApiError> {
    let caller = caller(principal)?;
    let said = body(bytes);
    if !said.is_object() {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "bad json"));
    }
    Ok((caller, said))
}

/// `POST /calls/ring` with `{reason, opening_line, agent}`: the owner's own tools ring for
/// the agent they name. (An agent rings as itself with its own tool, `clarp-admin call ring`.)
async fn ring(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let said = match ring_asked(&principal, &bytes) {
        Ok((_, said)) => said,
        Err(refused) => return refused.into_response(),
    };
    let desk = app.calls.clone();
    answered(desk.ring(&app, "", &said).await)
}

/// `GET /calls/ring`: the ring that rings now, or with `?ring_id=` that one, and the
/// owner's switches.
async fn ring_look(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(asked): Query<HashMap<String, String>>,
) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = asked.get("ring_id").cloned().unwrap_or_default();
    let desk = app.calls.clone();
    // What a client is shown is what it may be told of: a live ring only a phone that can
    // hold one, a call the user started only its own phone.
    if let Err(why) = desk.recover_openings(&app).await {
        return ApiError::from(why).into_response();
    }
    let looked = desk.rings_light(&app, |rings, _, with, (out, _)| {
        rings.look_as((&ring_id, &caller), &with.world, with.at.now_ms, out)
    });
    answered(looked.await)
}

/// `POST /calls/ring/answer` with `{ring_id}`: the user takes the call. A call starts with
/// the agent on the floor, and the answer hands back the opening line to play first.
async fn ring_answer(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: axum::http::HeaderMap,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = text(&said, "ring_id");
    let desk = app.calls.clone();
    let asked = rings::Answer {
        principal: &caller,
        ring_id: &ring_id,
        conversation_mode: &said["conversation_mode"],
        opening_mode: said.get("opening_mode"),
        request_id: &said["request_id"],
        client_nonce: &said["client_nonce"],
        // A live call's model is chosen for the client that answers.
        client: crate::render_spec::client(&headers),
    };
    // A ring is answered as it was placed: with a call, or with the grant of a live one.
    let names = live::Names::new();
    let taken = desk.rings(&app, |rings, calls, with, effects| {
        let given = rings::Given {
            roster: with.roster,
            new_id: with.new_id,
            minted: names.minted(),
        };
        rings.answer_projected(
            calls,
            &asked,
            (given, |calls, answer| {
                crate::heard::call::project(&app, calls, answer)
            }),
            &with.world,
            with.at,
            effects,
        )
    });
    answered(taken.await)
}

/// `POST /calls/ring/decline` with `{ring_id}`: the user does not take the call.
async fn ring_decline(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = text(&said, "ring_id");
    let desk = app.calls.clone();
    let declined = desk.rings_light(&app, |rings, _, with, (out, _)| {
        rings.decline((&caller, &ring_id), with.at.now_ms, out)
    });
    answered(declined.await)
}

/// `POST /calls/ring/cancel` with `{ring_id}`: the ring is taken back before the user
/// answers, by the owner's own tools. (An agent takes back its own with its own tool.)
async fn ring_cancel(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let said = match ring_asked(&principal, &bytes) {
        Ok((_, said)) => said,
        Err(refused) => return refused.into_response(),
    };
    let ring_id = text(&said, "ring_id");
    let desk = app.calls.clone();
    let cancelled = desk.rings_light(&app, |rings, _, with, (out, _)| {
        rings.cancel(("", &ring_id), with.at.now_ms, out)
    });
    answered(cancelled.await)
}

/// `GET /calls/ring/settings`: the owner's switches for rings, and the newest of the trail.
async fn ring_settings(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
) -> Response {
    if let Err(refused) = caller(&principal) {
        return refused.into_response();
    }
    let desk = app.calls.clone();
    let shown = desk.read_rings(&app, |rings| Ok(rings.shown()));
    answered(shown.await)
}

/// `POST /calls/ring/settings` with `{enabled}` or `{show_reason}`: the owner turns rings
/// on or off, or says whether a locked phone shows why an agent calls.
async fn ring_settings_change(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let said = match ring_asked(&principal, &bytes) {
        Ok((_, said)) => said,
        Err(refused) => return refused.into_response(),
    };
    // The ring switch is the `call` event of the owner's notification choices: a change of it
    // is one change of those, with a version of its own, and every app is told the choices.
    let switched = said.get("enabled").is_some();
    let _writing = if switched {
        Some(app.notification_writer.lock().await)
    } else {
        None
    };
    if switched && let Err(unkept) = crate::notify_settings::next_version(&app).await {
        return answered(Err(unkept));
    }
    let desk = app.calls.clone();
    let changed = desk.rings_light(&app, |rings, _, with, (out, _)| {
        rings.change(&said, with.at.now_ms, out)
    });
    let changed = changed.await;
    if switched && matches!(changed, Ok(Ok(_))) {
        crate::notify_settings::tell_changed(&app).await;
    }
    answered(changed)
}

/// `POST /calls/ring/voip-token` with `{token, environment}`: a phone leaves the token an
/// incoming call would be pushed to. It is kept; this Host has no key of its own to push a
/// call with, so a ring reaches the phone as a notification that breaks through Focus.
async fn ring_voip_token(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let (token, environment) = (text(&said, "token"), text(&said, "environment"));
    let desk = app.calls.clone();
    let left = desk.rings_light(&app, |rings, _, with, (out, _)| {
        let modes = &said["supported_conversation_modes"];
        rings.voip_token(&caller, (&token, &environment, modes), with.at.now_ms, out)
    });
    answered(left.await)
}

pub fn routes() -> Router<App> {
    // A route for each change there is: anything else under `/calls/` is no route, as on
    // the Python Host.
    let changes = [
        "add", "remove", "hold", "resume", "switch", "transfer", "end",
    ];
    let router = Router::new()
        .route("/calls", get(snapshot).post(start))
        .route("/calls/ring", get(ring_look).post(ring))
        .route("/calls/ring/answer", post(ring_answer))
        .route("/calls/ring/opening", post(opening::claim))
        .route("/calls/ring/decline", post(ring_decline))
        .route("/calls/ring/cancel", post(ring_cancel))
        .route(
            "/calls/ring/settings",
            get(ring_settings).post(ring_settings_change),
        )
        .route("/calls/ring/voip-token", post(ring_voip_token));
    let router = live::routes(router);
    changes.iter().fold(router, |router, action| {
        let (path, action) = (format!("/calls/{action}"), (*action).to_string());
        let change = move |app: State<App>, principal: Extension<Principal>, bytes: Bytes| {
            change(app, principal, action.clone(), bytes)
        };
        router.route(&path, post(change))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod due_work_tests {
    use super::*;

    #[tokio::test]
    async fn ring_timers_report_a_refusal_and_retry_until_the_store_answers() {
        for (name, initial) in [
            ("startup", Duration::ZERO),
            ("expiry", Duration::from_millis(700)),
        ] {
            let place = crate::unkept::at_the_port::place(name);
            let app = place.app().await;
            place.refuse_reads(RINGS);
            let mut delays = Vec::new();
            let tick = look_at_rings(app.clone(), initial, |delay| {
                delays.push(delay);
                if delays
                    .iter()
                    .filter(|d| **d == Duration::from_secs(1))
                    .count()
                    == 2
                {
                    place.allow_reads();
                }
                assert!(delays.len() <= 3);
                std::future::ready(())
            });
            tick.await;
            let mut expected = Vec::new();
            if !initial.is_zero() {
                expected.push(initial);
            }
            expected.extend([Duration::from_secs(1); 2]);
            assert_eq!(delays, expected);
            assert!(app.calls.books.lock().await.is_some());
            assert_eq!(
                *place.said.lock().unwrap(),
                [
                    "clarp-host: the records of the kind ring could not be read: storage failed: read refused here"
                ]
            );
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod said_tests {
    use clarp_actor::conversation::Versioned;
    use clarp_kernel::conversation::{Entry, Message, Reply, TurnEnd};
    use clarp_kernel::turn::Origin;
    use serde_json::json;

    use super::said_in_the_call;

    fn trigger(name: &str) -> Origin {
        Origin::Trigger { name: name.into() }
    }

    fn row(entry: Entry, at: i64) -> Versioned {
        Versioned::of(entry, at as u64, at)
    }

    fn message(id: &str, origin: Origin, at: i64) -> Versioned {
        row(
            Entry::Message(Message {
                id: id.into(),
                text: id.into(),
                origin,
                ..Message::default()
            }),
            at,
        )
    }

    fn reply(id: &str, origin: Origin, trace: Option<&str>, at: i64) -> Versioned {
        row(
            Entry::Reply(Reply {
                id: id.into(),
                text: id.into(),
                origin,
                trace_id: trace.map(str::to_owned),
                ..Reply::default()
            }),
            at,
        )
    }

    /// The row that closed its turn.
    fn closing(mut row: Versioned) -> Versioned {
        row.turn = Some(
            serde_json::from_value::<TurnEnd>(json!({
                "id": "t-1", "turn": 1, "closes": row.entry.id(), "status": "completed",
                "ended_at_ms": 0, "tool_count": 0, "note_count": 0,
            }))
            .unwrap(),
        );
        row
    }

    fn texts(rows: &[Versioned], since: i64) -> Vec<(bool, &str)> {
        said_in_the_call(rows, since)
            .into_iter()
            .map(|(_, by_user, text)| (by_user, text))
            .collect()
    }

    /// Issues 734 and 735: a call quotes what was said in it. The user's words, and what the
    /// agent answered them, also after they joined a turn a goal's wake began; never another
    /// agent's message, a goal's wake, or what was answered them before the user joined.
    #[test]
    fn a_call_quotes_what_was_said_in_it() {
        let opening = format!("{}abc", clarp_kernel::calls::OPENING_TRACE);
        let rows = vec![
            // Before the call began: not quoted.
            message("u-before", Origin::User, 5),
            // The agent rang: its opening line was said.
            message("u-open", trigger("automation"), 10),
            closing(reply("r-open", trigger("automation"), Some(&opening), 11)),
            // The user answered, and was answered.
            message("u-yes", Origin::User, 20),
            closing(reply("r-yes", Origin::User, None, 21)),
            // A goal's wake: what the agent said to it was not said in the call ...
            message("u-task-goal-1", trigger("automation"), 30),
            reply("r-goal", trigger("automation"), Some("task-goal-1"), 31),
            // ... until the user's words joined that turn: spoken from then on, to its end.
            message("u-joined", trigger("oracle"), 32),
            closing(reply(
                "r-joined",
                trigger("automation"),
                Some("task-goal-1"),
                33,
            )),
            // Another agent's message and its answer: no one in the call.
            message(
                "u-peer",
                Origin::Agent {
                    agent_id: "a-2".into(),
                },
                40,
            ),
            closing(reply(
                "r-peer",
                Origin::Agent {
                    agent_id: "a-2".into(),
                },
                None,
                41,
            )),
            // The conversation fork read the user's words while the agent's own turn worked
            // for another agent: what that turn wrote for the agent was not said in the call.
            message("u-forked", Origin::User, 45),
            {
                let mut for_the_peer = reply(
                    "r-for-the-peer",
                    Origin::Agent {
                        agent_id: "a-2".into(),
                    },
                    None,
                    46,
                );
                for_the_peer.coordination = Some("a-2".into());
                closing(for_the_peer)
            },
            // A trace that looks like an opening, of another origin: not an opening line.
            closing(reply(
                "r-fake",
                Origin::Agent {
                    agent_id: "a-2".into(),
                },
                Some(&opening),
                50,
            )),
        ];
        assert_eq!(
            texts(&rows, 10),
            [
                (false, "r-open"),
                (true, "u-yes"),
                (false, "r-yes"),
                (true, "u-joined"),
                (false, "r-joined"),
                (true, "u-forked"),
            ]
        );
        // Work between a reply's parts is not an answer.
        let mut commentary = reply("r-work", Origin::User, None, 60);
        commentary.commentary = true;
        assert!(
            texts(&[message("u-go", Origin::User, 59), commentary], 0)
                .iter()
                .all(|(by_user, _)| *by_user)
        );
    }
}
