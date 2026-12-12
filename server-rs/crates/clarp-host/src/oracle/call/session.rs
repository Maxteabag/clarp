//! Active Oracle voice call session loop, provenance recording, and WebSocket route.

use super::*;

/// The one task of a call: everything of the call that changes is here.
struct Session<'a> {
    app: &'a App,
    call: &'a Call,
    machine: Conversation,
    began: Instant,
    said: Said,
    /// The routing that is under way, and the place of the action it waits for.
    route: Option<Route>,
    doing: Option<(i64, usize)>,
    came: mpsc::UnboundedSender<Came>,
    /// What was to be kept of the talk could not be, once in this call: said once.
    unkept: bool,
}

impl Session<'_> {
    fn now(&self) -> Now {
        let ms = i64::try_from(self.began.elapsed().as_millis()).unwrap_or(i64::MAX);
        Now {
            ms,
            wall_ms: self.app.clock.now_ms(),
        }
    }

    fn opened(&self) -> Opened<'_> {
        Opened {
            thread_id: &self.call.thread_id,
            owner: &self.call.owner,
            connection: &self.call.token,
        }
    }

    /// The delegations of this call, as the book has them now.
    async fn rows(&self) -> Vec<Delegation> {
        if self.machine.owned().is_empty() {
            return Vec::new();
        }
        let rows = delegations::rows_of(self.app, self.machine.owned()).await;
        rows.unwrap_or_default()
    }

    /// What the conversation said to keep of the talk is kept. `false`: the thread is no
    /// longer this call's, and the call is over. What is too much to keep, or what the store
    /// could not take, ends nothing: the call goes on, and a call that goes on in its place
    /// reads what was kept last. That it was not kept is said once a call, and not what.
    async fn keeps(&mut self) -> bool {
        let Some(state) = self.machine.to_keep() else {
            return true;
        };
        let (opened, now_ms) = (self.opened(), self.app.clock.now_ms());
        let kept = with_memory(self.app, |memory| memory.save(opened, &state, now_ms));
        let why = match kept.await {
            Ok(Ok(())) => return true,
            Ok(Err(why)) => why,
            Err(_) => threads::STORE_FAILED,
        };
        match threads::not_kept(why, &mut self.unkept) {
            threads::NotKept::Ends => false,
            threads::NotKept::GoesOn { say } => {
                if let Some(say) = say {
                    eprintln!("clarp-host: {say}");
                }
                true
            }
        }
    }

    /// The actions the routing began are written down. `acts`: and something is about to be
    /// done for one, which is done only for the call that still has its thread. `false`: an
    /// action was not taken as begun, or the thread is another call's now.
    async fn admits(&mut self, acts: bool) -> bool {
        let begun = self.machine.begun();
        if begun.is_empty() && !acts {
            return true;
        }
        let (opened, now_ms) = (self.opened(), self.app.clock.now_ms());
        let taken = with_memory(self.app, |memory| {
            for action in &begun {
                let handed: Value = serde_json::from_str(&action.arguments).unwrap_or(Value::Null);
                let place = (action.revision, action.index);
                memory.admission(opened, place, (&action.tool, &handed), now_ms)?;
            }
            Ok::<bool, &'static str>(memory.has(opened))
        });
        matches!(taken.await, Ok(Ok(true)))
    }

    /// One step of the routing that is under way, and what it needs next is set going.
    async fn routed(&mut self, fed: Fed<'_>) {
        let Some(mut route) = self.route.take() else {
            return;
        };
        let (rows, now) = (self.rows().await, self.now());
        let mut step = self
            .machine
            .route_step(&mut route, fed, &rows, &mut self.said, now);
        // An action is written down as begun before anything is done for it. One that is
        // not taken as begun fails its routing, and the call goes on.
        let acts = matches!(step, Step::Write(_) | Step::Do { .. });
        if !self.admits(acts).await && acts {
            let failed = Fed::Failed;
            step = self
                .machine
                .route_step(&mut route, failed, &rows, &mut self.said, now);
        }
        let (app, came) = (self.app.clone(), self.came.clone());
        match step {
            Step::Over => return,
            // Whether the user has been quiet for long enough is looked at where it comes
            // back.
            Step::Wait => {
                let _ = came.send(Came::Quiet);
            }
            Step::Ask(question) => {
                let Some(key) = self.call.key.clone() else {
                    return;
                };
                tokio::spawn(async move {
                    let answer = router::asked(&app, &key, routing::request(&question)).await;
                    let _ = came.send(Came::Answer(answer));
                });
            }
            Step::Write(provenance) => {
                let folder = app.config.data_dir.join("media").join(HANDOFF_FILES);
                tokio::spawn(async move {
                    let written =
                        tokio::task::spawn_blocking(move || written(&folder, &provenance));
                    let _ = came.send(Came::Written(written.await.ok().flatten()));
                });
            }
            Step::Do {
                name,
                arguments,
                call_id,
                admitted,
            } => {
                self.doing = Some(admitted);
                let who = (self.call.owner.clone(), self.call.asked.contact.clone());
                tokio::spawn(async move {
                    let wanted = (name.as_str(), &arguments, call_id.as_str());
                    let done = tools::execute(&app, (&who.0, &who.1), wanted).await;
                    let _ = came.send(Came::Done(done));
                });
            }
        }
        self.route = Some(route);
    }

    /// Something that was done apart came back.
    async fn came(&mut self, came: Came) {
        match came {
            Came::Quiet => {
                let now = self.now();
                if now.ms < self.machine.quiet_at() {
                    // The user spoke again meanwhile: it is waited once more.
                    let wait = u64::try_from(self.machine.quiet_at() - now.ms).unwrap_or(0);
                    let came = self.came.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(wait)).await;
                        let _ = came.send(Came::Quiet);
                    });
                    return;
                }
                let contact = self.call.asked.contact.as_str();
                let contact_there = if contact == rules::INTERNAL_PRIMARY_SESSION {
                    super::super::ensure_internal_primary(self.app)
                        .await
                        .is_ok()
                } else {
                    let directory = self.app.fleet.directory();
                    let agents = tools::agents(&directory);
                    tool_rules::resolve(&agents, &json!(contact)).is_ok()
                };
                let roster = tools::router_roster(self.app, contact).await;
                let quiet = Fed::Quiet {
                    roster: &roster,
                    contact_there,
                };
                self.routed(quiet).await;
            }
            Came::Answer(Some(answer)) => self.routed(Fed::Answer(&answer)).await,
            Came::Written(Some(path)) => self.routed(Fed::Written(&path)).await,
            Came::Answer(None) | Came::Written(None) => self.routed(Fed::Failed).await,
            Came::Done(done) => {
                // What an agent was told to leave is not told as a result of this call,
                // whatever else came of the tool: of the work as the book has it now.
                if let Some(session) = &done.left {
                    let rows = self.rows().await;
                    let now = self.now();
                    self.machine.supersede(session, &rows, now);
                }
                let place = self.doing.take();
                let (Some(place), Some(receipt)) = (place, done.receipt) else {
                    return self.routed(Fed::Failed).await;
                };
                // The action is ended with what its tool answered, before the voice is told.
                let (opened, now_ms) = (self.opened(), self.app.clock.now_ms());
                let book = delegations::all(self.app).await.unwrap_or_default();
                let finished = with_memory(self.app, |memory| {
                    let owner_of = |operation: &str| {
                        let found = book.iter().find(|row| row.delegation_id == operation);
                        found.map(|row| row.owner_principal.clone())
                    };
                    memory.finish(opened, place, &receipt, &owner_of, now_ms)
                });
                match finished.await {
                    Ok(Ok(())) => self.routed(Fed::Receipt(&receipt)).await,
                    _ => self.routed(Fed::Failed).await,
                }
            }
        }
    }

    /// Something the desk of the handoffs says to tell this call.
    fn handoff(&mut self, what: ToCall) {
        let now = self.now();
        let (machine, said) = (&mut self.machine, &mut self.said);
        match what {
            ToCall::Session(frame) => said.phone(frame),
            ToCall::Offer(persona) => machine.handoff_offer(&persona, said, now),
            ToCall::Mirror(record) => machine.handoff_mirror(&record, said),
            ToCall::Hold => machine.handoff_hold(),
            ToCall::Resume => machine.handoff_resume(),
            ToCall::Failed {
                persona,
                reason,
                note,
            } => machine.handoff_failed((&persona, &reason, note), said, now),
            ToCall::Returned(persona) => machine.handoff_returned(&persona, said, now),
        }
    }

    /// Time passes: what waits for the user is read where the call says it is the moment.
    async fn ticked(&mut self) {
        let now = self.now();
        let looks = self.machine.tick(&mut self.said, now);
        let waits = looks.then(|| {
            let listed = library::inbox(self.app, true, false);
            let listed = listed["items"].as_array().cloned().unwrap_or_default();
            let decisions = attention::pending(&listed, attention::PENDING_MOST);
            // What each agent last finished for its user, as its own thread has it.
            let directory = self.app.fleet.directory();
            let views = directory.members.iter().map(|member| member.agent.view());
            let views: Vec<_> = views.collect();
            let had = views.iter().filter_map(|view| view.finished.as_deref());
            let at = self.app.clock.now_ms();
            let finished = attention::finished(had, at, attention::PENDING_MOST);
            (decisions, finished)
        });
        let waiting = waits.as_ref().map(|(decisions, completions)| Waiting {
            decisions,
            completions,
        });
        let rows = self.rows().await;
        let claim = self.machine.ticked(&rows, waiting, &mut self.said, now);
        if let Some(claim) = claim {
            let (opened, now_ms) = (self.opened(), self.app.clock.now_ms());
            let told = with_memory(self.app, |memory| {
                let what = (claim.kind, claim.id.as_str());
                memory.claim(opened, what, (claim.reference_ts, false), now_ms)
            });
            let _ = told.await;
        }
    }
}

/// The name of the zone the clocks of this machine show: what it was told (`TZ`), else what
/// its own time is linked to. Nothing where neither names one: the world's own time.
pub(crate) fn zone_of_this_machine() -> String {
    let told = std::env::var("TZ").unwrap_or_default();
    let told = told.trim_start_matches(':');
    if !told.is_empty() {
        return told.to_string();
    }
    let linked = std::fs::read_link("/etc/localtime").unwrap_or_default();
    let linked = linked.to_string_lossy();
    let name = linked.split_once("zoneinfo/").map_or("", |(_, name)| name);
    name.to_string()
}

/// Writes where a request came from, for the agent that is handed the request: a file of
/// its own in a folder only the owner reads. Says where it is.
fn written(folder: &std::path::Path, provenance: &Value) -> Option<String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let mut made = std::fs::DirBuilder::new();
    made.recursive(true).mode(0o700).create(folder).ok()?;
    let file = folder.join(format!("handoff-{}.json", ids::hex(8)));
    let mut options = std::fs::OpenOptions::new();
    let mut open = options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)
        .ok()?;
    open.write_all(python::dumps(provenance).as_bytes()).ok()?;
    Some(file.to_string_lossy().into_owned())
}

/// What a phone is told when the voice of its call is gone without a word.
fn voice_lost() -> Value {
    json!({ "type": "error", "error": { "message": "Oracle v2 disconnected" } })
}

/// Carries one call on its socket, from the voice's first word to the end, and lets the
/// thread and the voice go as a call is to leave them.
pub(super) async fn carried(app: &App, mut line: Line, mut voice: Upstream, call: Call) {
    // A relay may discard optional upgrade headers. The phone switches
    // only after this in-band acknowledgement on this particular socket.
    if call.binary_audio {
        line.tell(Told::Text(pcm::READY.into())).await;
    }
    let (stops, mut stopped) = mpsc::unbounded_channel::<()>();
    app.oracle.calls.runs(&call.owner, stops);
    let (came, mut comes) = mpsc::unbounded_channel::<Came>();
    let opened = Opened {
        thread_id: &call.thread_id,
        owner: &call.owner,
        connection: &call.token,
    };
    // What was kept of the thread, with what its lost receipts are known to have come to.
    let book = delegations::all(app).await.unwrap_or_default();
    let now_ms = app.clock.now_ms();
    let zone = threads::zone_named(&zone_of_this_machine());
    // What the owner wrote for the Oracle: the languages its user speaks, and whether it
    // plays cues.
    let owners = OwnerFile::new(app.config.speech_keys.clone());
    let file = owners.read().unwrap_or_default();
    let written = file.get("oracle").and_then(|oracle| oracle.as_table());
    let of_oracle = |name: &str| written.and_then(|oracle| oracle.get(name));
    let codes = of_oracle("languages").and_then(|codes| serde_json::to_value(codes).ok());
    let languages = voice::languages(&codes.unwrap_or(Value::Null));
    let no_cues = of_oracle("earcons").and_then(toml::Value::as_bool) == Some(false);
    let roster = {
        let directory = app.fleet.directory();
        tools::voice_roster(&directory, &call.asked.contact)
    };
    let direct = call.asked.strategy == Strategy::DirectContact;
    let begun = with_memory(app, |memory| {
        let _ = memory.reconcile(opened, &book, now_ms);
        let saved = memory.load(opened).unwrap_or(Value::Null);
        let work = memory.work(opened, &book).unwrap_or_default();
        let told = memory.told_of(opened.thread_id);
        let excerpt = Excerpt {
            thread_id: opened.thread_id,
            state: &saved,
            work: &work,
            contexts: &[],
            roster: &roster,
        };
        let history = threads::history(&excerpt, now_ms, &zone);
        let work: Vec<String> = work.iter().map(|row| row.delegation_id.clone()).collect();
        let thread = Thread {
            thread_id: opened.thread_id,
            saved: &saved,
            work: &work,
            contexts: &[],
            told: &told,
        };
        let begin = Begin {
            provider_session: opened.connection,
            principal: opened.owner,
            strategy: call.asked.strategy,
            contact: &call.asked.contact,
            direct_prefix: &ids::hex(16),
            thread,
            ids: Ids::new(&ids::hex(12)),
        };
        (Conversation::begin(begin, now_ms), history)
    });
    let Ok((mut machine, history)) = begun.await else {
        line.tell(Told::Close(ENDED_WELL, String::new())).await;
        return;
    };
    if let Some(second) = voice.machine() {
        second.languages = languages.clone();
        machine.use_gemini();
    } else if voice.eleven_model().is_some() {
        machine.use_elevenlabs();
    }
    if no_cues {
        machine.without_earcons();
    }
    let mut session = Session {
        app,
        call: &call,
        machine,
        began: Instant::now(),
        said: Said::default(),
        route: None,
        doing: None,
        came,
        unkept: false,
    };
    // From here on the call can be put through to an agent, where its phone asked for that:
    // the phone is told which call this is before anything else of it, and before the voice
    // is told that the call begins.
    let known = handoff_rules::Call {
        principal: call.owner.clone(),
        voice_session_id: call.token.clone(),
        provider_session: call.token.clone(),
        thread_id: call.thread_id.clone(),
        capable: call.asked.handoff,
        handoff_id: call.asked.handoff_id.clone(),
        held: false,
    };
    let mut handoff_tells = handoffs::opened(app, known).await;
    while let Ok(what) = handoff_tells.try_recv() {
        session.handoff(what);
    }
    if direct {
        // A phone that asked for it is told that no router is asked in this call.
        let is_internal = call.asked.contact == rules::INTERNAL_PRIMARY_SESSION;
        let mut frame = json!({
            "type": "oracle_v2.routing_mode",
            "strategy": call.asked.strategy.word(),
            "primary_contact": if is_internal { "" } else { call.asked.contact.as_str() },
            "operator_model_called": false,
        });
        if is_internal {
            frame["internal_primary"] = json!(true);
        }
        session.said.phone(frame);
    }
    // Of what the owner prepared for the contact, the voice is told the words.
    let prepared = call.asked.vocabulary.as_ref();
    let beginning = Beginning {
        // The model this Host advertises of its calls (`GET /oracle/status`): the same value.
        model: voice.eleven_model().unwrap_or(app.config.live_model),
        roster: Some(&roster),
        direct,
        vocabulary: prepared.map(|context| &context["terms"]),
        history: history.as_array().map_or(&[][..], Vec::as_slice),
        languages: &languages,
    };
    session
        .said
        .voice(json!({ "type": "session.start", "session": voice::beginning(&beginning) }));
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut phone_spoke = Instant::now();
    let mut signs_seen = line.signs_of_life();
    // The kinds of event of the voice no part of this Host reads, said once a call.
    let mut unread: std::collections::HashSet<String> = std::collections::HashSet::new();
    let ending = loop {
        // What the step before this told is said now, in its order; then what it said to
        // keep is kept.
        if !voice.current(app)
            || (voice.managed()
                && app
                    .fleet
                    .directory()
                    .by_session(&call.asked.contact)
                    .is_some_and(|member| !member.record.speaks_to_cloud()))
        {
            line.tell(Told::Text(python::dumps_ascii(&voice_lost())))
                .await;
            break Ending::VoiceGone;
        }
        let mut voice_gone = false;
        for output in std::mem::take(&mut session.said.0) {
            if voice_gone && voice.managed() {
                break;
            }
            match output {
                Output::Voice(event) if voice.managed() => {
                    tokio::select! {
                        Some(()) = stopped.recv() => voice_gone = true,
                        _ = line.gone() => voice_gone = true,
                        sent = voice.send(app, event) => voice_gone |= sent.is_err(),
                    }
                }
                Output::Voice(event) => voice_gone |= voice.send(app, event).await.is_err(),
                Output::Hook(hook) => voice_gone |= voice.hook(hook).await.is_err(),
                Output::Phone(event) => {
                    line.tell(pcm::outgoing(&event, call.binary_audio)).await;
                }
            }
        }
        if voice.events.is_empty() && voice.due() {
            voice_gone |= voice.resume("go_away").await.is_err();
        }
        if !voice_gone && let Some(event) = voice.events.pop_front() {
            // A kind of event of the voice nothing here reads (a session's standby, a kind to
            // come) is passed over, and said once a call by its type alone. What the Host put
            // there itself (`oracle_v2.*`, as a second voice's reconnect) is no such event.
            let own = event["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("oracle_v2."));
            if !own
                && let Some(kind) = clarp_kernel::live_call::unread_voice_event(&event)
                && unread.insert(kind.clone())
            {
                eprintln!("oracleVoiceEventUnread type={kind}");
            }
            let now = session.now();
            session.machine.voice(&event, &mut session.said, now);
            continue;
        }
        if voice_gone {
            line.tell(Told::Text(python::dumps_ascii(&voice_lost())))
                .await;
            break Ending::VoiceGone;
        }
        if session.machine.closed() {
            // The voice said that the call is over.
            break Ending::VoiceGone;
        }
        if !session.keeps().await {
            break Ending::Left;
        }
        // One routing at a time: the next thing the voice wanted is taken up when the one
        // before is over.
        if session.route.is_none()
            && let Some(ident) = session.machine.next_wanted()
        {
            session.route = Some(session.machine.route(&ident));
            session.routed(Fed::Begin).await;
            continue;
        }
        tokio::select! {
            biased;
            // A later call of the same phone takes this one's place.
            Some(()) = stopped.recv() => break Ending::Replaced,
            Some(came) = comes.recv() => session.came(came).await,
            // What became of a handoff of this call, as its desk says to tell it.
            Some(what) = handoff_tells.recv() => session.handoff(what),
            said = voice.socket.next() => {
                let event = match said {
                    Some(Ok(Message::Text(text))) => serde_json::from_str::<Value>(text.as_str()).ok(),
                    Some(Ok(Message::Binary(bytes))) => serde_json::from_slice::<Value>(&bytes).ok(),
                    // The voice ended the call in its own way: nothing more is said.
                    Some(Ok(Message::Close(_))) if !voice.adapted() => break Ending::VoiceGone,
                    other @ (Some(Ok(Message::Close(_))) | Some(Err(_)) | None) => {
                        if !voice.managed() {
                            match other {
                                Some(Ok(Message::Close(Some(frame)))) => {
                                    eprintln!(
                                        "oracleV2UpstreamClose code={} reason={:?}",
                                        frame.code, frame.reason
                                    );
                                }
                                Some(Err(err)) => eprintln!("oracleV2UpstreamError err={err}"),
                                _ => {}
                            }
                            if voice.resume("connection_lost").await == Ok(true) { continue; }
                            if voice.machine().is_some_and(|s| !s.began) {
                                app.oracle.calls.health(false);
                            }
                        }
                        line.tell(Told::Text(python::dumps_ascii(&voice_lost()))).await;
                        break Ending::VoiceGone;
                    }
                    Some(Ok(_)) => None,
                };
                if let Some(event) = event.filter(Value::is_object) && voice.receive(app,event).await.is_err() {
                    line.tell(Told::Text(python::dumps_ascii(&voice_lost()))).await;
                    break Ending::VoiceGone;
                }
            }
            heard = tokio::time::timeout_at(phone_spoke + PHONE_IDLE, line.heard()) => {
                phone_spoke = Instant::now();
                let signs = line.signs_of_life();
                let alive = signs != signs_seen;
                signs_seen = signs;
                match heard {
                    Ok(Some(frame)) => {
                        let Some(text) = pcm::incoming(frame, call.binary_audio) else { continue };
                        let now = session.now();
                        if voice.managed() && let Some(input) = super::super::managed::Input::phone(&text) {
                            session.said.voice(input);
                            continue;
                        }
                        let phoned = session.machine.phone(&text, &mut session.said, now);
                        if matches!(phoned, Phoned::Close { .. }) {
                            app.oracle.calls.closing(&call.owner);
                        }
                    }
                    // It said nothing for a while, and was there all the same.
                    Err(_) if alive => {}
                    // The phone is gone, or it gave no sign of life for too long.
                    Ok(None) | Err(_) => break Ending::Left,
                }
            }
            _ = tick.tick() => session.ticked().await,
        }
    };
    if matches!(ending, Ending::Left) {
        // The voice is told that the call is over, and given a moment to say that it took it.
        let bye = async {
            let _ = voice.send(app, json!({"type":"session.close"})).await;
            if voice.adapted() {
                return;
            }
            while let Some(Ok(said)) = voice.socket.next().await {
                let closed = matches!(&said, Message::Text(text) if text.as_str().contains("session.closed"));
                if closed || matches!(said, Message::Close(_)) {
                    break;
                }
            }
        };
        let _ = tokio::time::timeout(VOICE_ENDS_WITHIN, bye).await;
    }
    if !matches!(ending, Ending::Replaced) {
        // The end of the call is kept with its thread: a call that begins soon goes on as
        // this one.
        let now = session.now();
        session.machine.ends(now);
        let _ = session.keeps().await;
    }
    if let Some(used) = voice.used() {
        eprintln!(
            "oracleV2Close provider=gemini seconds={} voice_estimate_usd={} reconnects={}",
            used["seconds"],
            session.machine.usage()["voice_estimate_usd"],
            used["reconnects"]
        );
    }
    if voice.managed() {
        let _ = tokio::time::timeout(VOICE_ENDS_WITHIN, voice.socket.close(None)).await;
    } else {
        let _ = voice.socket.close(None).await;
    }
    line.tell(Told::Close(ENDED_WELL, String::new())).await;
    handoffs::closed(app, &call.owner, &call.token).await;
}

pub(in crate::oracle) fn routes() -> Router<App> {
    Router::new().route("/oracle/v2", get(socket))
}
