//! The actor against a world that plays the shim: turns run, restarts lose nothing, and no turn
//! starts twice.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use clarp_actor::conversation::{ReadAt, Versioned, Which};
use clarp_actor::{
    Action, Actor, ImportedRow, Marks, Noted, Outputs, Profile, ShimOrder, Stepped, TRACE_TAKEN,
    TraceTaken, TurnFate,
};
use clarp_backend::Backend;
use clarp_backend::claude::Claude;
use clarp_backend::scripted::Scripted;
use clarp_codec::standard_set;
use clarp_kernel::conversation::{Entry, Message, ToolStatus};
use clarp_kernel::journal::kind;
use clarp_kernel::spoken::{CUT_OFF, KEPT_FOR_MS, Line as SpokenLine, LineState, Said};
use clarp_kernel::turn::{Admission, Origin, Outcome, TurnId};
use clarp_ports::codec::CodecSet;
use clarp_ports::log::{AgentLog, Kinds, LogEngine, LogError};
use clarp_spool::{Entry as Line, Record, ShimEvent, SpoolWriter};
use clarp_store_mem::MemEngine;
use serde_json::json;

static WORLDS: AtomicU64 = AtomicU64::new(0);

/// Everything around one agent's actor: its disk, its shims, and the clock.
struct World {
    root: PathBuf,
    engine: Box<dyn LogEngine>,
    profile: Profile,
    backend: Arc<dyn Backend>,
    now_ms: i64,
    /// The shims that have a turn, by turn: each is the writer of that turn's spool.
    shims: BTreeMap<u64, SpoolWriter>,
    /// Every turn a shim actually took, in order. A turn in here twice ran twice.
    took: Vec<u64>,
    /// Launches that found the turn taken.
    turned_away: u32,
    followed: Vec<u64>,
    stopped: Vec<u64>,
    /// What each launch gave its tool, in order.
    prompts: Vec<String>,
    /// Whether the machine reaches the provider, as a check of the network finds it.
    network_up: bool,
    /// How often the network was checked.
    network_checks: u32,
}

impl World {
    fn new(name: &str) -> Self {
        let n = WORLDS.fetch_add(1, Ordering::SeqCst);
        let root =
            std::env::temp_dir().join(format!("clarp-actor-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let profile = Profile {
            agent_id: "a1".to_string(),
            session: "maximus".to_string(),
            conversation_id: "conv-1".to_string(),
            dir: root.join("agents/a1"),
            run_dir: root.join("run"),
            cwd: root.join("work"),
            model: None,
            effort: None,
            told: None,
            tool_env: vec![("CLARP_HOST_ADDR".to_string(), "127.0.0.1:1".to_string())],
            stop_grace_ms: 3_000,
            keep_spools: false,
            accounts: clarp_kernel::recovery::Accounts::None,
            epoch: "epoch-test".to_string(),
            hides_coordination: true,
        };
        Self {
            root,
            engine: Box::new(MemEngine::new()),
            profile,
            backend: Arc::new(Scripted::echo()),
            now_ms: 1_000,
            shims: BTreeMap::new(),
            took: Vec::new(),
            turned_away: 0,
            followed: Vec::new(),
            stopped: Vec::new(),
            prompts: Vec::new(),
            network_up: true,
            network_checks: 0,
        }
    }

    fn tick(&mut self) -> i64 {
        self.now_ms += 10;
        self.now_ms
    }

    /// Starts the server's side: opens the actor from what is on disk, and does what it asks.
    fn open(&mut self) -> Actor {
        let log = self
            .engine
            .open(&self.profile.dir, standard_set("zstd").unwrap())
            .unwrap();
        let now = self.tick();
        let (mut actor, out) =
            Actor::open(self.profile.clone(), self.backend.clone(), log, now).unwrap();
        self.carry_out(&mut actor, out);
        actor
    }

    /// Does what the actor asked, and what follows from that, until nothing is asked.
    fn carry_out(&mut self, actor: &mut Actor, first: Outputs) {
        let mut asked = vec![first];
        while let Some(out) = asked.pop() {
            for action in out.actions {
                match action {
                    Action::Launch(order) => {
                        self.launch(&order);
                        let now = self.tick();
                        asked.push(actor.spool_changed(now).unwrap());
                    }
                    Action::Follow { turn, .. } => self.followed.push(turn.0),
                    Action::FollowExit { turn, .. } => self.followed.push(turn.0),
                    Action::Stop { turn, .. } => self.stopped.push(turn.0),
                    Action::Steer { .. } => panic!("the scripted tool cannot be steered"),
                    Action::Fork(_) | Action::ForkFollow { .. } => {
                        panic!("these agents have no fork")
                    }
                    Action::CheckNetwork { turn, attempts } => {
                        self.network_checks += 1;
                        let now = self.tick();
                        let up = self.network_up;
                        asked.push(actor.network_checked(turn, attempts, up, now).unwrap());
                    }
                }
            }
        }
    }

    /// A shim is started for a turn. It takes the turn only if no shim has it.
    fn launch(&mut self, order: &ShimOrder) {
        assert!(
            order.stdin_file.is_file(),
            "the message is on disk before a shim is asked to read it"
        );
        self.prompts
            .push(std::fs::read_to_string(&order.stdin_file).unwrap());
        match SpoolWriter::create(&order.spool) {
            Ok(writer) => {
                self.shims.insert(order.turn.0, writer);
                self.took.push(order.turn.0);
                self.write(order.turn.0, Line::Shim(ShimEvent::Spawned { pid: 4_242 }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                self.turned_away += 1;
            }
            Err(error) => panic!("the spool cannot be made: {error}"),
        }
    }

    /// The shim of a turn appends to its spool. The server may or may not be there.
    fn write(&mut self, turn: u64, entry: Line) {
        let t = self.tick();
        let shim = self.shims.get_mut(&turn).expect("the turn has a shim");
        shim.append(&Record { t, entry }).unwrap();
    }

    fn says(&mut self, turn: u64, line: &str) {
        self.write(turn, Line::Out(line.to_string()));
    }

    fn exits(&mut self, turn: u64, code: Option<i32>, signal: Option<i32>) {
        self.write(turn, Line::Shim(ShimEvent::Exited { code, signal }));
        self.shims.remove(&turn);
    }

    /// Lets time pass to when the turn that waits is due, checks the network where it waits
    /// for it, and answers with what the actor asks when the turn is tried again: not yet
    /// carried out. `None`: nothing is due any more.
    fn due(&mut self, actor: &mut Actor) -> Option<Outputs> {
        loop {
            let at = actor.retry_at()?;
            self.now_ms = self.now_ms.max(at);
            let mut out = actor.retry_due(self.now_ms).unwrap();
            while let [Action::CheckNetwork { turn, attempts }] = out.actions.as_slice() {
                let (turn, attempts) = (*turn, *attempts);
                self.network_checks += 1;
                let now = self.tick();
                out = actor
                    .network_checked(turn, attempts, self.network_up, now)
                    .unwrap();
            }
            if !out.actions.is_empty() {
                return Some(out);
            }
        }
    }

    /// Tells the actor its spool has grown, and does what it asks.
    fn hint(&mut self, actor: &mut Actor) -> Outputs {
        let now = self.tick();
        let out = actor.spool_changed(now).unwrap();
        let seen = out.clone();
        self.carry_out(actor, out);
        seen
    }

    fn send(&mut self, actor: &mut Actor, id: &str, text: &str, admission: Admission) -> Outputs {
        let now = self.tick();
        let (_, out) = actor.send(&message(id, text), admission, now).unwrap();
        let seen = out.clone();
        self.carry_out(actor, out);
        seen
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn message(id: &str, text: &str) -> Message {
    Message {
        id: id.to_string(),
        text: text.to_string(),
        origin: Origin::User,
        trace_id: None,
        sender: None,
        client: None,
        ..Message::default()
    }
}

/// A conversation as a client would show it: each thing's id with what it says.
fn shown(actor: &Actor) -> Vec<(String, String)> {
    shown_rows(&actor.tail(1_000).unwrap().entries)
}

fn shown_rows(rows: &[Versioned]) -> Vec<(String, String)> {
    rows.iter()
        .map(|version| {
            let says = match &version.entry {
                Entry::Message(message) => format!("user: {}", message.text),
                Entry::Reply(reply) if version.live => format!("writing: {}", reply.text),
                Entry::Reply(reply) => format!("agent: {}", reply.text),
                Entry::Tool(call) => format!("{} {:?} {:?}", call.name, call.status, call.output),
                Entry::Notice(notice) => format!("notice: {}", notice.code),
                Entry::TurnEnd(end) => format!("end: {}", end.status),
                Entry::Commentary(part) => format!("along the way: {}", part.reply),
                Entry::Note(note) => format!("note: {}", note.text),
                Entry::Imported(imported) => format!(
                    "from before, {}: {}",
                    imported.row["role"].as_str().unwrap_or("?"),
                    imported.row["text"].as_str().unwrap_or("")
                ),
            };
            (version.entry.id().to_string(), says)
        })
        .collect()
}

fn pair(id: &str, says: &str) -> (String, String) {
    (id.to_string(), says.to_string())
}

#[test]
fn form_answers_wait_and_reach_the_agent_but_are_not_chat_rows() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../clarp-kernel/tests/fixtures/form-answer-reads.json"
    ))
    .unwrap();
    let ordinary = vectors["ordinary_id"].as_str().unwrap();
    let answer =
        clarp_kernel::artifacts::forms::answer_row_id(vectors["submission_id"].as_str().unwrap());
    let mut world = World::new("form-answer-reads");
    let mut actor = world.open();
    world.send(&mut actor, "u-opening", "opening", Admission::Queue);
    world.send(
        &mut actor,
        &format!("u-{ordinary}"),
        "ordinary",
        Admission::Queue,
    );
    world.send(&mut actor, &answer, "the user's answers", Admission::Later);
    drop(actor);

    let mut actor = world.open();
    let queue = actor.queue_state();
    assert_eq!(Some(queue.waiting as u64), vectors["count"].as_u64());
    assert_eq!(Some(queue.listed as u64), vectors["listed"].as_u64());
    assert!(
        actor
            .queue()
            .unwrap()
            .iter()
            .any(|item| item.message_id == answer)
    );

    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    let before_answer = actor.status().head_revision;
    world.exits(2, Some(0), None);
    world.hint(&mut actor);

    let app = actor.tail_of(1, Which::chat(true)).unwrap();
    assert_eq!(
        Some(app.entries[0].entry.id()),
        vectors["app_rows"][0].as_str()
    );
    let all = actor.tail_of(1, Which::All).unwrap();
    assert_eq!(
        Some(all.entries[0].entry.id()),
        vectors["agent_rows"][1].as_str()
    );
    let clarp_kernel::conversation::Entry::Message(message) = &all.entries[0].entry else {
        panic!("the answer reached the agent as a prompt");
    };
    assert_eq!(message.text, "the user's answers");
    let delta = actor.after_of(before_answer, 1, Which::chat(true)).unwrap();
    assert!(delta.entries.iter().all(|row| row.entry.id() != answer));
    assert_eq!(delta.latest_revision, all.head_revision);

    world.says(3, "form reply");
    world.exits(3, Some(0), None);
    world.hint(&mut actor);
    let latest = actor.tail_of(1, Which::chat(true)).unwrap();
    let older = actor
        .before_of(latest.entries[0].entry.id(), 1, Which::chat(true))
        .unwrap()
        .unwrap();
    assert_eq!(
        Some(older.entries[0].entry.id()),
        vectors["preview"].as_str()
    );
}

#[test]
fn a_message_runs_as_a_turn_and_the_reply_grows_and_settles_in_the_conversation() {
    let mut world = World::new("turn");
    let mut actor = world.open();
    assert_eq!(actor.status().live, None);

    let now = world.tick();
    let (sent, out) = actor
        .send(&message("u-1", "go"), Admission::Queue, now)
        .unwrap();
    assert_eq!(
        (sent.turn, sent.queued, sent.duplicate),
        (Some(TurnId(1)), false, false)
    );
    let order = match &out.actions[..] {
        [Action::Launch(order)] => order.clone(),
        other => panic!("a message to a free agent launches its turn, not {other:?}"),
    };
    assert_eq!(std::fs::read(&order.stdin_file).unwrap(), b"go\n");
    assert_eq!(order.spool, world.profile.spool_path(TurnId(1)));
    assert_eq!(order.program, "sh");
    assert!(actor.status().live.as_ref().unwrap().starting);
    world.carry_out(&mut actor, out);
    assert_eq!(world.took, vec![1]);
    assert!(
        !actor.status().live.as_ref().unwrap().starting,
        "the shim said the tool is up"
    );
    let opened = actor.tail(10).unwrap();
    assert_eq!(shown(&actor), vec![pair("u-1", "user: go")]);

    // The reply as it is written: shown, with a revision of its own, and not stored.
    world.says(1, r#"{"session": "s1"}"#);
    world.says(1, "Let me");
    assert!(world.hint(&mut actor).changed.conversation);
    let first = actor.after(opened.latest_revision, 10).unwrap();
    assert_eq!(first.entries.len(), 1);
    assert!(first.entries[0].live);
    assert!(first.latest_revision > opened.latest_revision);
    world.says(1, "look.");
    world.hint(&mut actor);
    let second = actor.after(first.latest_revision, 10).unwrap();
    assert_eq!(
        second.entries.len(),
        1,
        "the reply changed, so it is newer again"
    );
    assert!(second.entries[0].revision > first.entries[0].revision);
    assert_eq!(
        shown(&actor),
        vec![
            pair("u-1", "user: go"),
            pair("r-1-1", "writing: Let me\nlook.")
        ]
    );
    assert_eq!(actor.status().backend_session.as_deref(), Some("s1"));

    // The tool ends: the reply is stored under the id it was shown with, above every revision
    // it had while it was written.
    world.exits(1, Some(0), None);
    let ended = world.hint(&mut actor);
    assert!(ended.changed.status && ended.changed.conversation);
    let last = actor.after(second.latest_revision, 10).unwrap();
    assert_eq!(last.entries.len(), 1);
    assert!(!last.entries[0].live && last.entries[0].revision > second.entries[0].revision);
    assert_eq!(
        shown(&actor),
        vec![
            pair("u-1", "user: go"),
            pair("r-1-1", "agent: Let me\nlook.")
        ]
    );
    let status = actor.status();
    assert_eq!(status.live, None);
    assert_eq!(status.last.unwrap().outcome, Outcome::Completed);
    assert!(
        !world.profile.spool_path(TurnId(1)).exists()
            && !world.profile.stdin_path(TurnId(1)).exists(),
        "a turn that is in the log leaves no files behind"
    );
    assert!(
        actor
            .after(last.latest_revision, 10)
            .unwrap()
            .entries
            .is_empty(),
        "and a client that has it all is given nothing"
    );
}

#[test]
fn a_message_sent_twice_is_one_turn() {
    let mut world = World::new("twice");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    let now = world.tick();
    let (again, out) = actor
        .send(&message("u-1", "go"), Admission::Queue, now)
        .unwrap();
    assert!(again.duplicate && out.actions.is_empty() && !out.changed.conversation);
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(world.took, vec![1]);
    assert_eq!(actor.status().waiting, vec![]);
    assert_eq!(shown(&actor).len(), 1);
}

#[test]
fn what_waits_enters_the_conversation_when_its_turn_starts_whether_said_or_left_for_later() {
    let mut world = World::new("later");
    let mut actor = world.open();
    let ids = |actor: &Actor| {
        actor
            .tail(100)
            .unwrap()
            .entries
            .iter()
            .map(|version| version.entry.id().to_string())
            .collect::<Vec<_>>()
    };
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    // Said while the agent is busy, or left for later: in the queue, not in the conversation
    // (issue 491: a row above an answer that had not read it told the user it was ignored).
    let head = actor.head_revision();
    let said = world.send(&mut actor, "u-2", "and this", Admission::Queue);
    assert!(!said.changed.conversation && said.changed.queue);
    let left = world.send(&mut actor, "u-3", "when you are done", Admission::Later);
    assert!(!left.changed.conversation && left.changed.queue);
    assert_eq!(ids(&actor), vec!["u-1"]);
    assert_eq!(
        actor.head_revision(),
        head,
        "what is not in the conversation does not change it"
    );
    let waiting: Vec<(String, String)> = actor
        .queue()
        .unwrap()
        .into_iter()
        .map(|waiting| (waiting.message_id, waiting.text))
        .collect();
    assert_eq!(
        waiting,
        vec![
            ("u-2".to_string(), "and this".to_string()),
            ("u-3".to_string(), "when you are done".to_string())
        ],
        "both wait their turn"
    );

    world.says(1, "One.");
    world.exits(1, Some(0), None);
    let before = actor.head_revision();
    world.hint(&mut actor);
    assert_eq!(world.took, vec![1, 2]);
    assert_eq!(
        ids(&actor),
        vec!["u-1", "r-1-1", "u-2"],
        "its turn started: now it is in the conversation, after the answer before it"
    );
    let page = actor.after(before, 10).unwrap();
    let newer: Vec<&str> = page.entries.iter().map(|v| v.entry.id()).collect();
    // The end of the turn before it comes first: a reader of what is newer is given the
    // answer before the row that starts the next turn (issue 798).
    assert_eq!(
        newer,
        vec!["r-1-1", "u-2"],
        "the answer is told its end before the row that starts the next turn"
    );
    world.says(2, "Two.");
    world.exits(2, Some(0), None);
    let before = actor.head_revision();
    world.hint(&mut actor);
    assert_eq!(world.took, vec![1, 2, 3]);
    assert_eq!(
        ids(&actor),
        vec!["u-1", "r-1-1", "u-2", "r-2-1", "u-3"],
        "each message stands above the answer that read it"
    );
    // A client that asks what is newer is given the answer that closed the turn before it and
    // then the message (issue 798), and holds the newest revision afterwards.
    let page = actor.after(before, 10).unwrap();
    let newer: Vec<&str> = page.entries.iter().map(|v| v.entry.id()).collect();
    assert_eq!(newer, vec!["r-2-1", "u-3"]);
    assert_eq!(page.latest_revision, actor.head_revision());
    assert_eq!(
        page.entries[1].revision,
        actor.head_revision(),
        "the head is the conversation's newest change, not the log's newest item"
    );

    // A restart changes nothing about the conversation, and does not move its head.
    let (head, all) = (actor.head_revision(), ids(&actor));
    drop(actor);
    let mut actor = world.open();
    assert_eq!((actor.head_revision(), ids(&actor)), (head, all));
    world.says(3, "Three.");
    world.exits(3, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(world.took, vec![1, 2, 3], "and no turn ran twice");
    assert_eq!(actor.status().waiting, vec![]);
}

#[test]
fn a_stopped_turn_keeps_earlier_output_and_discards_output_from_retirement() {
    let mut world = World::new("stop-output");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "stop this", Admission::Queue);
    let (_, out) = actor.stop("peter", world.tick()).unwrap();
    world.carry_out(&mut actor, out);
    world.says(1, "An answer printed after Stop.");
    world.exits(1, Some(0), None);
    world.hint(&mut actor);

    let tail = actor.tail(10).unwrap();
    assert_eq!(tail.entries.len(), 1, "the late reply is not a row");
    let row = &tail.entries[0];
    assert_eq!(row.entry.id(), "u-1");
    let end = row.turn.as_ref().unwrap();
    assert_eq!(end.closes, "u-1");
    assert_eq!(end.status, "interrupted");

    world.send(&mut actor, "u-2", "stop this too", Admission::Queue);
    world.says(2, "Words printed before Stop.");
    let (_, out) = actor.stop("peter", world.tick()).unwrap();
    world.carry_out(&mut actor, out);
    world.says(2, "More words printed after Stop.");
    world.exits(2, Some(0), None);
    world.hint(&mut actor);
    let rows = shown(&actor);
    assert!(
        rows.iter()
            .any(|(_, text)| text.contains("Words printed before Stop."))
    );
    assert!(
        rows.iter()
            .all(|(_, text)| !text.contains("More words printed after Stop."))
    );
}

#[test]
fn a_stop_is_passed_to_the_shim_and_a_direct_message_takes_the_place_of_the_live_turn() {
    let mut world = World::new("stop");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.send(&mut actor, "u-2", "later", Admission::Queue);
    assert_eq!(actor.status().waiting, vec![TurnId(2)]);

    let now = world.tick();
    let (told, out) = actor.stop("peter", now).unwrap();
    assert_eq!(told, 1);
    assert!(matches!(
        &out.actions[..],
        [Action::Stop { turn: TurnId(1), grace_ms: 3_000, socket }] if *socket == world.profile.socket_path(TurnId(1))
    ));
    world.carry_out(&mut actor, out);
    let status = actor.status();
    assert!(status.paused && status.live.as_ref().unwrap().stopping);
    // The tool goes, by the signal the shim sent it.
    world.exits(1, None, Some(15));
    world.hint(&mut actor);
    let status = actor.status();
    assert_eq!(
        status.last.unwrap().outcome,
        Outcome::stopped(clarp_kernel::control::Control::by("peter"))
    );
    assert_eq!(
        (status.live, status.waiting),
        (None, vec![TurnId(2)]),
        "what waited is held"
    );

    // The user says something new: it runs although the mailbox is held.
    world.send(&mut actor, "u-3", "this instead", Admission::Direct);
    assert_eq!(world.took, vec![1, 3]);
    // And another, while that one runs: the live turn is told to make way.
    let replaced = world.send(&mut actor, "u-4", "no, this", Admission::Direct);
    assert!(matches!(
        &replaced.actions[..],
        [Action::Stop {
            turn: TurnId(3),
            ..
        }]
    ));
    world.exits(3, None, Some(15));
    world.hint(&mut actor);
    assert_eq!(world.took, vec![1, 3, 4]);
    world.says(4, "Here.");
    world.exits(4, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(
        actor.status().waiting,
        vec![TurnId(2)],
        "still held, until a resume"
    );
    let now = world.tick();
    let (was_held, out) = actor.resume("peter", now).unwrap();
    assert!(was_held);
    world.carry_out(&mut actor, out);
    assert_eq!(world.took, vec![1, 3, 4, 2]);
    let now = world.tick();
    assert!(
        !actor.resume("peter", now).unwrap().0,
        "a mailbox that is not held cannot be resumed"
    );
    assert_eq!(world.stopped, vec![1, 3]);
}

#[test]
fn a_turn_whose_shim_is_gone_without_a_word_is_interrupted_and_the_next_one_runs() {
    let mut world = World::new("gone");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.send(&mut actor, "u-2", "next", Admission::Queue);
    world.says(1, "Half an ans");
    // The shim dies with its tool: no last record. All the server learns is that nobody answers.
    world.shims.remove(&1);
    let now = world.tick();
    let out = actor.shim_gone(TurnId(1), 1, now).unwrap();
    assert!(out.changed.status);
    world.carry_out(&mut actor, out);
    assert!(matches!(
        actor.status().last.unwrap().outcome,
        Outcome::Interrupted { .. }
    ));
    assert_eq!(world.took, vec![1, 2], "the next message runs");
    assert!(
        shown(&actor).contains(&pair("r-1-1", "agent: Half an ans")),
        "what the agent had written before it was cut off is kept"
    );
    assert_eq!(actor.status().live.unwrap().turn, TurnId(2));
    // News about a turn that is over changes nothing.
    let now = world.tick();
    assert_eq!(
        actor.shim_gone(TurnId(1), 1, now).unwrap(),
        Outputs::default()
    );
}

#[test]
fn a_shim_that_cannot_be_started_leaves_the_turn_waiting_with_the_reason() {
    let mut world = World::new("nostart");
    let mut actor = world.open();
    let now = world.tick();
    let (_, out) = actor
        .send(&message("u-1", "go"), Admission::Queue, now)
        .unwrap();
    assert!(matches!(&out.actions[..], [Action::Launch(_)]));
    // The world could not start the shim at all: nothing was given to the tool, and the turn
    // waits to be tried again (R121), with the reason.
    let now = world.tick();
    let out = actor
        .launch_failed(TurnId(1), 1, "clarp-shim: no such file", now)
        .unwrap();
    assert!(out.actions.is_empty());
    let live = actor.status().live.unwrap();
    assert_eq!(live.moved_at_ms, now, "it changed when it began to wait");
    let parked = live.parked.unwrap();
    assert_eq!(
        (parked.kind.as_str(), parked.reason.as_str()),
        ("not_started", "clarp-shim: no such file")
    );
    // A shim that started and could not start the tool says so in the spool: the same.
    let mut world = World::new("nostart-tool");
    let mut actor = world.open();
    let now = world.tick();
    let (_, out) = actor
        .send(&message("u-2", "again"), Admission::Queue, now)
        .unwrap();
    let Action::Launch(order) = &out.actions[0] else {
        panic!("the message launches");
    };
    let mut spool = SpoolWriter::create(&order.spool).unwrap();
    spool
        .append(&Record {
            t: now,
            entry: Line::Shim(ShimEvent::SpawnFailed {
                error: "claude: not found".to_string(),
            }),
        })
        .unwrap();
    world.hint(&mut actor);
    let parked = actor.status().live.unwrap().parked.unwrap();
    assert_eq!(parked.reason, "claude: not found");
    assert_eq!(actor.retry_at(), Some(now + 1_000));
}

#[test]
fn a_conversation_is_read_in_pages() {
    let mut world = World::new("pages");
    let mut actor = world.open();
    for n in 1..=6u64 {
        world.send(
            &mut actor,
            &format!("u-{n}"),
            &format!("message {n}"),
            Admission::Queue,
        );
        world.says(n, &format!("answer {n}"));
        world.exits(n, Some(0), None);
        world.hint(&mut actor);
    }
    let ids = |page: &clarp_actor::conversation::Page| {
        page.entries
            .iter()
            .map(|version| version.entry.id().to_string())
            .collect::<Vec<_>>()
    };
    let newest = actor.tail(4).unwrap();
    assert_eq!(ids(&newest), vec!["u-5", "r-5-1", "u-6", "r-6-1"]);
    assert!(newest.has_more);
    let older = actor.before("u-5", 4).unwrap().unwrap();
    assert_eq!(ids(&older), vec!["u-3", "r-3-1", "u-4", "r-4-1"]);
    assert!(older.has_more);
    let oldest = actor.before("u-3", 10).unwrap().unwrap();
    assert_eq!(ids(&oldest), vec!["u-1", "r-1-1", "u-2", "r-2-1"]);
    assert!(!oldest.has_more);
    assert!(actor.before("nobody", 4).unwrap().is_none());

    // Catching up from the beginning, a few at a time, gives everything once, in order.
    let mut cursor = 0;
    let mut caught = Vec::new();
    loop {
        let page = actor.after(cursor, 5).unwrap();
        // A row that changed is given again: the reply a turn ended on, when the turn ends.
        caught.extend(ids(&page));
        assert!(page.latest_revision >= cursor);
        cursor = page.latest_revision;
        if !page.has_more {
            break;
        }
    }
    let everything = ids(&actor.tail(100).unwrap());
    let mut once = Vec::new();
    for id in &caught {
        if !once.contains(id) {
            once.push(id.clone());
        }
    }
    assert_eq!(once, everything, "everything, in the order it first came");
    assert_eq!(cursor, actor.head_revision());
    // And the rows that closed a turn say how it ended.
    let closed: Vec<String> = actor
        .tail(100)
        .unwrap()
        .entries
        .iter()
        .filter(|row| {
            row.turn
                .as_ref()
                .is_some_and(|end| end.status == "completed")
        })
        .map(|row| row.entry.id().to_string())
        .collect();
    assert_eq!(
        closed,
        vec!["r-1-1", "r-2-1", "r-3-1", "r-4-1", "r-5-1", "r-6-1"]
    );
}

/// Whoever keeps a time and no revision (the Goal keeper: where a goal's next update reads
/// from is a time) is told the revision the conversation had then, and reads on from it.
#[test]
fn what_was_written_after_a_time_is_read_from_the_revision_the_conversation_had_then() {
    let mut world = World::new("revision-at");
    let mut actor = world.open();
    let mut after_turn = Vec::new();
    for n in 1..=6u64 {
        world.send(
            &mut actor,
            &format!("u-{n}"),
            &format!("message {n}"),
            Admission::Queue,
        );
        world.says(n, &format!("answer {n}"));
        world.exits(n, Some(0), None);
        world.hint(&mut actor);
        after_turn.push(world.tick());
    }
    let since = |actor: &Actor, ts_ms: i64| {
        let revision = actor.revision_at(ts_ms).unwrap();
        let page = actor.after(revision, 100).unwrap();
        let ids = page.entries.iter();
        ids.map(|version| version.entry.id().to_string())
            .collect::<Vec<_>>()
    };
    // After the third turn: the three that followed, and nothing of the three before.
    assert_eq!(
        since(&actor, after_turn[2]),
        vec!["u-4", "r-4-1", "u-5", "r-5-1", "u-6", "r-6-1"]
    );
    assert_eq!(since(&actor, after_turn[4]), vec!["u-6", "r-6-1"]);
    // Before anything was written: all of it. After everything: nothing.
    assert_eq!(actor.revision_at(0).unwrap(), 0);
    assert_eq!(since(&actor, 0).len(), 12);
    assert_eq!(since(&actor, after_turn[5]), Vec::<String>::new());
    assert_eq!(actor.revision_at(i64::MAX).unwrap(), actor.head_revision());
    // A time in the middle of a turn: the turn's message was written by then, its answer
    // was not, and the answer is what is read.
    let asked_at = {
        let page = actor.tail(100).unwrap();
        let fifth = page.entries.iter().find(|row| row.entry.id() == "u-5");
        fifth.unwrap().ts_ms
    };
    assert_eq!(since(&actor, asked_at), vec!["r-5-1", "u-6", "r-6-1"]);
}

#[test]
fn a_takeover_reads_every_record_at_the_fence_before_it_consumes_the_hold() {
    use std::io::Write;

    let block = |kind| {
        Line::Out(
            json!({
                "type": "stream_event",
                "event": {"type": "content_block_start", "content_block": {"type": kind}}
            })
            .to_string(),
        )
    };
    for (record, quiet) in [
        (block("thinking"), true),
        (block("text"), false),
        (block("tool_use"), false),
        (Line::Out("not JSON".to_string()), false),
        (Line::Err("unknown diagnostic".to_string()), false),
        (
            Line::Hook {
                name: "tool".to_string(),
                data: json!({}),
            },
            false,
        ),
        (
            Line::Out(r#"{"type":"result","subtype":"success"}"#.to_string()),
            false,
        ),
    ] {
        let mut world = World::new("takeover-fence");
        world.backend = Arc::new(Claude::new());
        let mut actor = world.open();
        world.send(&mut actor, "u-first", "first text", Admission::Queue);
        world.send(&mut actor, "u-second", "second text", Admission::Queue);
        let offer = actor.takeover_offer(TurnId(2)).unwrap().unwrap();
        let spool = world.profile.spool_path(TurnId(1));
        let before = std::fs::metadata(&spool).unwrap().len();
        world.write(1, record.clone());
        let after = std::fs::metadata(&spool).unwrap().len();

        // The actor has not been told of the appended record. It must judge the actual
        // fence, which can be ahead of the last notification it received.
        assert!(actor.takeover_quiet(&offer, before).unwrap());
        assert_eq!(
            actor.takeover_quiet(&offer, after).unwrap(),
            quiet,
            "{record:?}"
        );
        assert!(!actor.takeover_quiet(&offer, after - 1).unwrap());
        assert!(!actor.takeover_quiet(&offer, after + 1).unwrap());
        std::fs::OpenOptions::new()
            .append(true)
            .open(&spool)
            .unwrap()
            .write_all(b"{\"t\":42,\"s\":\"out")
            .unwrap();
        let with_half_line = std::fs::metadata(&spool).unwrap().len();
        assert!(!actor.takeover_quiet(&offer, with_half_line).unwrap());

        actor.stop("user", world.tick()).unwrap();
        assert!(!actor.takeover_quiet(&offer, after).unwrap());
        assert!(actor.takeover_offer(TurnId(2)).unwrap().is_none());
    }
}

#[test]
fn a_confirmed_takeover_closes_the_first_row_and_leaves_the_third_message_waiting() {
    let mut world = World::new("takeover-confirmed");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-first", "first text", Admission::Queue);
    let mut follow_up = message("u-second", "second text");
    follow_up.trace_id = Some("trace-second".to_string());
    actor
        .send(&follow_up, Admission::Queue, world.tick())
        .unwrap();
    world.send(&mut actor, "u-third", "third text", Admission::Queue);
    let offer = actor
        .request_takeover_hold(TurnId(2), world.tick())
        .unwrap()
        .unwrap();
    let log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let before_freeze = log
        .read_after(0, clarp_ports::log::Kinds::only(kind::AGENT_EVENT), 30)
        .unwrap();
    assert!(before_freeze.iter().any(|item| {
        matches!(
            serde_json::from_slice::<clarp_kernel::agent::AgentEvent>(&item.body),
            Ok(clarp_kernel::agent::AgentEvent::TakeoverOffered {
                from: TurnId(1),
                into: TurnId(2),
                attempt: 1,
            })
        )
    }));
    let fence = std::fs::metadata(world.profile.spool_path(TurnId(1)))
        .unwrap()
        .len();
    let input = clarp_kernel::takeover::Input::ClaudeFresh {
        first: offer.first.clone(),
    };
    assert!(
        !actor
            .select_takeover(
                &offer,
                fence - 1,
                "new-provider-session".to_string(),
                input.clone(),
                world.tick(),
            )
            .unwrap()
    );
    assert!(actor.selected_takeover().is_none());
    assert!(
        actor
            .select_takeover(
                &offer,
                fence,
                "new-provider-session".to_string(),
                input,
                world.tick(),
            )
            .unwrap()
    );
    assert_eq!(actor.selected_takeover().unwrap().fence, fence);

    world.exits(1, None, Some(9));
    let out = actor.finish_takeover(TurnId(1), world.tick()).unwrap();
    let order = out
        .actions
        .iter()
        .find_map(|action| match action {
            Action::Launch(order) => Some(order),
            _ => None,
        })
        .unwrap();
    assert_eq!(order.turn, TurnId(2));
    assert!(
        order
            .args
            .windows(2)
            .any(|pair| pair == ["--session-id", "new-provider-session"])
    );
    assert!(!order.args.iter().any(|arg| arg == "--resume"));
    let stdin = std::fs::read_to_string(&order.stdin_file).unwrap();
    assert_eq!(stdin.lines().count(), 1);
    let prompt: serde_json::Value = serde_json::from_str(&stdin).unwrap();
    assert_eq!(
        prompt["message"]["content"],
        json!([{"type":"text","text":"first text"}, {"type":"text","text":"second text"}])
    );
    let chat = actor.tail(10).unwrap();
    let ids: Vec<_> = chat.entries.iter().map(|row| row.entry.id()).collect();
    assert_eq!(ids, ["u-first", "u-second"]);
    let first = chat
        .entries
        .iter()
        .find(|row| row.entry.id() == "u-first")
        .unwrap();
    let end = first.turn.as_ref().unwrap();
    assert_eq!(end.status, "replaced");
    assert_eq!(end.replaced_by.as_deref(), Some("trace-second"));
    assert_eq!(actor.queue().unwrap()[0].message_id, "u-third");
    assert!(actor.takeover_offer(TurnId(3)).unwrap().is_none());
}

#[test]
fn restart_resolves_a_takeover_only_with_its_marker_and_exit() {
    for consumed in [false, true] {
        let mut world = World::new("takeover-restart");
        world.backend = Arc::new(Claude::new());
        let mut actor = world.open();
        world.send(&mut actor, "u-first", "first", Admission::Queue);
        world.send(&mut actor, "u-second", "second", Admission::Queue);
        let offer = actor.takeover_offer(TurnId(2)).unwrap().unwrap();
        let fence = std::fs::metadata(world.profile.spool_path(TurnId(1)))
            .unwrap()
            .len();
        assert!(
            actor
                .select_takeover(
                    &offer,
                    fence,
                    "replacement-session".to_string(),
                    clarp_kernel::takeover::Input::ClaudeFresh {
                        first: offer.first.clone(),
                    },
                    world.tick(),
                )
                .unwrap()
        );
        drop(actor);
        if consumed {
            world.write(
                1,
                Line::Shim(ShimEvent::Takeover {
                    fence,
                    replaced_by: 2,
                }),
            );
            let actor = world.open();
            assert!(actor.selected_takeover().is_some());
            assert_eq!(world.took, [1], "the marker alone cannot resolve a restart");
        }
        world.exits(1, None, Some(9));

        let actor = world.open();
        assert!(actor.selected_takeover().is_none());
        assert_eq!(world.took, [1, 2]);
        let input: serde_json::Value =
            serde_json::from_slice(&std::fs::read(world.profile.stdin_path(TurnId(2))).unwrap())
                .unwrap();
        let parts: Vec<_> = input["message"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|block| block["text"].as_str().unwrap())
            .collect();
        if consumed {
            assert_eq!(parts, ["first", "second"]);
            let page = actor.tail(10).unwrap();
            let first = page
                .entries
                .iter()
                .find(|row| row.entry.id() == "u-first")
                .unwrap();
            assert_eq!(first.turn.as_ref().unwrap().status, "replaced");
        } else {
            assert_eq!(parts, ["second"]);
            assert!(!actor.tail(10).unwrap().entries.iter().any(|row| {
                row.turn
                    .as_ref()
                    .is_some_and(|end| end.status == "replaced")
            }));
        }
    }
}

// ---- restarts -------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Event {
    Send(&'static str, &'static str),
    Says(u64, &'static str),
    Exits(u64),
}

/// A row as a chat shows it: its id, what it says, the uses of its tools as they stand,
/// whether tool work came after it, and how its turn ended when it is the row that closed it.
type Shown = (String, String, String, bool, String);

fn chat(page: &clarp_actor::conversation::Page) -> Vec<Shown> {
    page.entries
        .iter()
        .map(|row| {
            let said = match &row.entry {
                Entry::Message(message) => format!("user: {}", message.text),
                Entry::Reply(reply) if row.live => format!("writing: {}", reply.text),
                Entry::Reply(reply) => format!("agent: {}", reply.text),
                Entry::Notice(notice) => format!("notice: {}", notice.code),
                other => format!("{other:?}"),
            };
            let tools: Vec<String> = row
                .tools
                .iter()
                .map(|call| format!("{} {:?}", call.id, call.status))
                .collect();
            let end = row.turn.as_ref().map(|end| end.status.clone());
            (
                row.entry.id().to_string(),
                said,
                tools.join(", "),
                row.commentary,
                end.unwrap_or_default(),
            )
        })
        .collect()
}

fn row(id: &str, said: &str, tools: &str, commentary: bool, end: &str) -> Shown {
    (
        id.to_string(),
        said.to_string(),
        tools.to_string(),
        commentary,
        end.to_string(),
    )
}

/// One message of Claude Code as it streams it: the message starts, what it says and each
/// tool it calls arrive, the message stops.
fn claude_message(world: &mut World, turn: u64, id: &str, said: &str, calls: &[&str]) {
    let piece = |event: serde_json::Value| json!({"type": "stream_event", "event": event});
    let name = format!("msg_{id}");
    let start = piece(json!({"type": "message_start", "message": {"id": name}}));
    world.says(turn, &start.to_string());
    if !said.is_empty() {
        let block = json!({"type": "text", "text": said});
        let text =
            piece(json!({"type": "content_block_start", "index": 0, "content_block": block}));
        world.says(turn, &text.to_string());
    }
    for call in calls {
        let block =
            json!({"type": "tool_use", "id": call, "name": "Bash", "input": {"command": "ls"}});
        let whole = json!({"type": "assistant", "message": {"id": name, "content": [block]}});
        world.says(turn, &whole.to_string());
    }
    world.says(turn, &piece(json!({"type": "message_stop"})).to_string());
}

/// What a tool gave back, as Claude Code says it.
fn claude_returns(world: &mut World, turn: u64, call: &str, output: &str, failed: bool) {
    let result =
        json!({"type": "tool_result", "tool_use_id": call, "content": output, "is_error": failed});
    let whole = json!({"type": "user", "message": {"role": "user", "content": [result]}});
    world.says(turn, &whole.to_string());
}

/// The phase of each message the live turn shows, beside whether the conversation keeps its
/// row as commentary: `(row, live phase, kept as commentary)`.
fn phases(actor: &mut Actor, now: i64) -> Vec<(String, String, bool)> {
    let shown = actor.shown_whole(now);
    let rows = actor.tail_of(100, Which::chat(true)).unwrap().entries;
    shown["items"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter(|item| item["kind"] == "message")
        .map(|item| {
            let row_id = item["row_id"].as_str().unwrap_or_default().to_string();
            let kept = rows.iter().find(|row| row.entry.id() == row_id);
            let kept = kept.unwrap_or_else(|| panic!("{row_id} is kept: {shown}"));
            let phase = item["phase"].as_str().unwrap_or_default().to_string();
            (row_id, phase, kept.commentary)
        })
        .collect()
}

#[test]
fn words_written_with_their_own_call_are_said_along_the_way_in_the_conversation_too() {
    let mut world = World::new("own-call");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    // It says something and calls a tool in the same message, the tool returns, and it answers.
    claude_message(&mut world, 1, "a", "Looking.", &["t1"]);
    claude_returns(&mut world, 1, "t1", "a.txt", false);
    claude_message(&mut world, 1, "b", "Done.", &[]);
    world.hint(&mut actor);
    let running = phases(&mut actor, world.tick());
    let first = running.iter().find(|(row, ..)| row == "r-a");
    let first = first.unwrap_or_else(|| panic!("the first words are shown: {running:?}"));
    assert_eq!(first.1, "commentary", "{running:?}");
    assert!(
        first.2,
        "the conversation keeps them as it shows them: {running:?}"
    );

    world.says(
        1,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Done."}"#,
    );
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    let ended = phases(&mut actor, world.tick());
    assert_eq!(
        ended,
        [
            ("r-a".to_string(), "commentary".to_string(), true),
            ("r-b".to_string(), "final".to_string(), false),
        ],
        "the live turn and the conversation give each message one phase, the answer final"
    );
}

#[test]
fn a_message_of_the_agent_is_one_row_with_the_tools_it_calls() {
    let mut world = World::new("message-rows");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    let opened = actor.tail(10).unwrap();

    // It says something and calls a tool: one row, with the tool's use on it.
    claude_message(&mut world, 1, "a", "Looking.", &["t1"]);
    world.hint(&mut actor);
    assert_eq!(
        chat(&actor.tail(10).unwrap()),
        [
            row("u-1", "user: go", "", false, ""),
            row("r-a", "agent: Looking.", "t1 Running", false, ""),
        ]
    );
    let first = actor.after(opened.latest_revision, 10).unwrap();
    assert_eq!(
        chat(&first),
        [row("r-a", "agent: Looking.", "t1 Running", false, "")],
        "the row is new once, though it and its tool's use are two things in the log"
    );

    // The tool returns: the row changed, and whoever asks what is newer is given it again.
    claude_returns(&mut world, 1, "t1", "a.txt", false);
    world.hint(&mut actor);
    let second = actor.after(first.latest_revision, 10).unwrap();
    assert_eq!(
        chat(&second),
        [row("r-a", "agent: Looking.", "t1 Ok", false, "")]
    );
    assert!(second.entries[0].revision > first.entries[0].revision);
    assert_eq!(second.entries[0].ts_ms, first.entries[0].ts_ms);

    // A message that says nothing and calls two tools is a row all the same. Tool work came
    // after what was said before: that row was said along the way, and changed with it.
    claude_message(&mut world, 1, "b", "", &["t2", "t3"]);
    world.hint(&mut actor);
    let third = actor.after(second.latest_revision, 10).unwrap();
    assert_eq!(
        chat(&third),
        [
            row("r-a", "agent: Looking.", "t1 Ok", true, ""),
            row("r-b", "agent: ", "t2 Running, t3 Running", false, ""),
        ]
    );
    assert!(third.entries[0].revision > second.entries[0].revision);
    assert!(
        actor
            .after(third.latest_revision, 10)
            .unwrap()
            .entries
            .is_empty()
    );
    claude_returns(&mut world, 1, "t2", "one", false);
    claude_returns(&mut world, 1, "t3", "broke", true);

    // Then it answers, and the turn ends on what it answered.
    claude_message(&mut world, 1, "c", "Done.", &[]);
    world.says(
        1,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Done."}"#,
    );
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    let whole = [
        row("u-1", "user: go", "", false, ""),
        row("r-a", "agent: Looking.", "t1 Ok", true, ""),
        row("r-b", "agent: ", "t2 Ok, t3 Error", false, ""),
        row("r-c", "agent: Done.", "", false, "completed"),
    ];
    assert_eq!(chat(&actor.tail(10).unwrap()), whole);
    assert_eq!(actor.status().last.unwrap().outcome, Outcome::Completed);

    // A page is counted in rows, whatever the tools of a row did meanwhile, and a row on an
    // older page is read as it is now.
    let newest = actor.tail(2).unwrap();
    assert_eq!(chat(&newest), whole[2..]);
    assert!(newest.has_more);
    let older = actor.before("r-b", 2).unwrap().unwrap();
    assert_eq!(chat(&older), whole[..2]);
    assert!(!older.has_more);
    let one = actor.before("r-c", 1).unwrap().unwrap();
    assert_eq!(chat(&one), whole[2..3]);
    assert!(one.has_more);

    // A row by its id is the row as it is now. A tool's use is no row.
    let by_id = actor.row("r-a").unwrap().unwrap();
    assert_eq!(by_id.tools[0].output.as_deref(), Some("a.txt"));
    assert!(by_id.commentary);
    assert!(actor.row("t1").unwrap().is_none());
    assert!(actor.row("c-r-a").unwrap().is_none());

    // Catching up from the beginning, two things at a time: every row, in the order it
    // first came, and the last word on each is how it is now.
    let mut cursor = 0;
    let mut caught: Vec<Shown> = Vec::new();
    loop {
        let page = actor.after(cursor, 2).unwrap();
        assert!(page.latest_revision >= cursor);
        cursor = page.latest_revision;
        caught.extend(chat(&page));
        if !page.has_more {
            break;
        }
    }
    assert_eq!(cursor, actor.head_revision());
    let mut ids: Vec<&str> = Vec::new();
    for (id, ..) in &caught {
        if !ids.contains(&id.as_str()) {
            ids.push(id);
        }
    }
    assert_eq!(ids, ["u-1", "r-a", "r-b", "r-c"]);
    for shown in &whole {
        let last = caught.iter().rfind(|row| row.0 == shown.0);
        assert_eq!(last, Some(shown));
    }

    // In the log a row is written once: where it stands. The uses of its tools, that tool
    // work came after it and how its turn ended are parts that name it.
    let log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let keys = |kinds| -> Vec<String> {
        let items = log.read_after(0, kinds, 100).unwrap();
        items.into_iter().filter_map(|item| item.key).collect()
    };
    assert_eq!(keys(kind::ROWS), ["u-1", "r-a", "r-b", "r-c"]);
    assert_eq!(
        keys(kind::CONVERSATION),
        [
            "u-1", "r-a", "t1", "t1", "c-r-a", "r-b", "t2", "t3", "t2", "t3", "r-c", "t-1"
        ]
    );
}

/// An agent's log that counts its commits: each append is one transaction, one sync to disk in
/// a store that syncs.
struct Commits {
    inner: Box<dyn AgentLog>,
    appends: Arc<AtomicU64>,
}

impl AgentLog for Commits {
    fn append(&mut self, items: &[clarp_ports::log::NewItem]) -> Result<u64, LogError> {
        self.appends.fetch_add(1, Ordering::SeqCst);
        self.inner.append(items)
    }
    fn last_seq(&self) -> Result<u64, LogError> {
        self.inner.last_seq()
    }
    fn read_after(
        &self,
        after: u64,
        kinds: Kinds,
        limit: usize,
    ) -> Result<Vec<clarp_ports::log::Item>, LogError> {
        self.inner.read_after(after, kinds, limit)
    }
    fn read_before(
        &self,
        before: u64,
        kinds: Kinds,
        limit: usize,
    ) -> Result<Vec<clarp_ports::log::Item>, LogError> {
        self.inner.read_before(before, kinds, limit)
    }
    fn find(&self, key: &str) -> Result<Option<clarp_ports::log::Item>, LogError> {
        self.inner.find(key)
    }
}

/// A Claude agent whose commits are counted, with a turn running and, where `waiting`, two
/// messages waiting behind it (issue 831's run: a held message and one sent while the turn
/// worked): the turn's tool calls a tool, the tool returns, it answers and its process exits,
/// all in the spool and none of it read yet.
fn a_turn_written_and_unread(name: &str, waiting: bool) -> (World, Actor, Arc<AtomicU64>) {
    let mut world = World::new(name);
    world.backend = Arc::new(Claude::new());
    let appends = Arc::new(AtomicU64::new(0));
    let log = Commits {
        inner: world
            .engine
            .open(&world.profile.dir, standard_set("zstd").unwrap())
            .unwrap(),
        appends: appends.clone(),
    };
    let now = world.tick();
    let (mut actor, out) = Actor::open(
        world.profile.clone(),
        world.backend.clone(),
        Box::new(log),
        now,
    )
    .unwrap();
    world.carry_out(&mut actor, out);
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    if waiting {
        world.send(&mut actor, "u-2", "then this", Admission::Later);
        world.send(&mut actor, "u-3", "and this", Admission::Queue);
    }
    claude_message(&mut world, 1, "a", "Looking.", &["t1"]);
    claude_returns(&mut world, 1, "t1", "a.txt", false);
    claude_message(&mut world, 1, "c", "Done.", &[]);
    world.says(
        1,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Done."}"#,
    );
    world.exits(1, Some(0), None);
    (world, actor, appends)
}

/// The keys of the rows that are on disk, read from the store and not from the actor.
fn rows_on_disk(world: &World) -> Vec<String> {
    let log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let items = log.read_after(0, kind::ROWS, 100).unwrap();
    items.into_iter().filter_map(|item| item.key).collect()
}

/// Issue 831: a turn's spool read in steps goes to the log one window at a time, each window
/// in one commit, and a step stops once its window is on disk, for what it wrote to be shown
/// before anything follows from it. The turn's answer and its end are on disk, and shown, before
/// the turn of the message that waited starts: its message file and its launch come with the
/// next step. The steps together make the commits one reading of the whole spool makes, and
/// leave the same conversation.
#[test]
fn a_spool_read_in_steps_shows_each_window_before_what_follows_it() {
    // One reading of the whole spool, as before: its commits, and where it leaves the chat.
    let (mut whole, mut read_whole, counted) = a_turn_written_and_unread("steps-whole", true);
    let before = counted.load(Ordering::SeqCst);
    let now = whole.tick();
    let out = read_whole.spool_changed(now).unwrap();
    let whole_commits = counted.load(Ordering::SeqCst) - before;
    whole.carry_out(&mut read_whole, out);
    let whole_chat = chat(&read_whole.tail(10).unwrap());
    assert_eq!(whole.took, [1, 2], "the waiting message ran next");

    // The same spool, a step at a time: what each step committed, and what was on disk and
    // launched when it stopped.
    let (mut world, mut actor, counted) = a_turn_written_and_unread("steps", true);
    let _ = actor.take_shown(world.now_ms);
    let mut steps: Vec<(u64, Stepped, Vec<String>, bool)> = Vec::new();
    loop {
        let before = counted.load(Ordering::SeqCst);
        let now = world.tick();
        let (out, stepped) = actor.spool_step(now).unwrap();
        let commits = counted.load(Ordering::SeqCst) - before;
        let on_disk = rows_on_disk(&world);
        // What is told of the turn is what is on disk: it is not over before its answer is.
        let _ = actor.take_shown(now);
        if actor.status().last.is_some() {
            assert!(on_disk.contains(&"r-c".to_string()), "{on_disk:?}");
        }
        let launches = out
            .actions
            .iter()
            .any(|action| matches!(action, Action::Launch(_)));
        steps.push((commits, stepped, on_disk, launches));
        world.carry_out(&mut actor, out);
        if stepped == Stepped::Done {
            break;
        }
        assert!(steps.len() < 20, "the steps end: {steps:?}");
    }
    let wrote: Vec<_> = steps
        .iter()
        .filter(|(_, stepped, ..)| *stepped == Stepped::Wrote)
        .collect();
    assert!(wrote.len() >= 2, "more than one window: {steps:?}");
    for (commits, ..) in &wrote {
        assert_eq!(*commits, 1, "a window is one commit: {steps:?}");
    }
    let (_, _, first_on_disk, _) = &steps[0];
    assert!(
        !first_on_disk.contains(&"r-c".to_string()),
        "the answer is read after the first window is on disk: {first_on_disk:?}"
    );
    // The step that wrote the answer stopped there. The message that waited entered the
    // conversation in the same commit as the turn's end (issue 798), but its turn was not
    // started: its message file and its launch come with the next step, after the answer and
    // the end were shown.
    let answered = steps
        .iter()
        .position(|(_, _, on_disk, _)| on_disk.contains(&"r-c".to_string()))
        .unwrap();
    let (_, stepped, on_disk, launches) = &steps[answered];
    assert_eq!(*stepped, Stepped::Wrote, "{steps:?}");
    assert!(on_disk.contains(&"u-2".to_string()), "{on_disk:?}");
    assert!(!launches, "{steps:?}");
    let (_, stepped, _, launches) = &steps[answered + 1];
    assert_eq!(*stepped, Stepped::More, "{steps:?}");
    assert!(launches, "{steps:?}");
    assert_eq!(world.took, [1, 2]);

    let stepped: u64 = steps.iter().map(|(commits, ..)| commits).sum();
    assert_eq!(stepped, whole_commits, "{steps:?}");
    assert_eq!(chat(&actor.tail(10).unwrap()), whole_chat);
}

/// A step after a written window that leaves no turn to follow says there is nothing more to
/// read: the Host asks for no further step, and reads the spool no more (issue 831). With no
/// message waiting, the turn's last window ends it, and the step after it is the last.
#[test]
fn the_step_after_a_turns_last_window_reads_nothing_more_when_no_turn_follows() {
    let (mut world, mut actor, _) = a_turn_written_and_unread("steps-last", false);
    let mut steps: Vec<Stepped> = Vec::new();
    loop {
        let now = world.tick();
        let (out, stepped) = actor.spool_step(now).unwrap();
        world.carry_out(&mut actor, out);
        steps.push(stepped);
        if stepped == Stepped::Done {
            break;
        }
        assert!(steps.len() < 20, "the steps end: {steps:?}");
    }
    // Each window is written by one step and followed by one more; the last of those is the
    // end of the reading, with no step that reads and finds nothing after it.
    assert!(steps.len() >= 4, "more than one window: {steps:?}");
    for pair in steps.chunks(2) {
        assert_eq!(pair[0], Stepped::Wrote, "{steps:?}");
    }
    assert_eq!(steps.len() % 2, 0, "{steps:?}");
    assert_eq!(steps[steps.len() - 1], Stepped::Done, "{steps:?}");
    assert!(
        steps[..steps.len() - 1]
            .iter()
            .all(|stepped| *stepped != Stepped::Done),
        "{steps:?}"
    );
    assert_eq!(actor.status().last.unwrap().outcome, Outcome::Completed);
    assert!(world.took == [1], "no other turn ran: {:?}", world.took);
}

/// The headlines of the status lines among live events, in order.
fn status_headlines(events: &[serde_json::Value]) -> Vec<String> {
    events
        .iter()
        .flat_map(|event| event["ops"].as_array().cloned().unwrap_or_default())
        .filter(|op| op["op"] == "status")
        .map(|op| {
            op["activity"]["headline"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

#[test]
fn a_provider_asked_again_is_on_the_live_status_line_until_it_answers() {
    let mut world = World::new("provider-retry");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    let now = world.tick();
    let _ = actor.take_shown(now);

    // What Claude Code 2.1.321 said while its provider stayed overloaded: it starts, asks, and
    // is told twice to wait.
    let recorded = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../clarp-backend/tests/fixtures/claude-2.1.321-overloaded.jsonl"
    ))
    .unwrap();
    for line in recorded
        .lines()
        .filter(|line| line.contains("\"type\":\"system\""))
    {
        world.says(1, line);
    }
    world.hint(&mut actor);
    let now = world.tick();
    let told = status_headlines(&actor.take_shown(now));
    assert_eq!(
        told.last().map(String::as_str),
        Some("API overloaded, retrying 2/2"),
        "{told:?}"
    );
    let now = world.tick();
    assert_eq!(
        actor.shown_whole(now)["activity"]["headline"],
        "API overloaded, retrying 2/2"
    );

    // The provider answers: the line says what the turn does now.
    claude_message(&mut world, 1, "a", "Here.", &[]);
    world.hint(&mut actor);
    let now = world.tick();
    let told = status_headlines(&actor.take_shown(now));
    assert!(
        told.last()
            .is_some_and(|headline| !headline.contains("retrying")),
        "{told:?}"
    );
    let now = world.tick();
    let whole = actor.shown_whole(now);
    let headline = whole["activity"]["headline"].as_str().unwrap_or("");
    assert!(!headline.contains("retrying"), "{whole:#}");
    assert!(
        !matches!(
            actor.status().live.map(|live| live.activity),
            Some(clarp_kernel::turn::Activity::Retrying(_))
        ),
        "the turn's own activity has moved on"
    );
}

#[test]
fn what_a_turn_said_before_a_restart_is_followed_by_the_tool_work_after_it() {
    let mut world = World::new("message-rows-restart");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    claude_message(&mut world, 1, "a", "Looking.", &[]);
    world.hint(&mut actor);

    // The server goes and comes back while the turn runs. What the turn has said is in the
    // log, and so is that no tool work has followed it.
    drop(actor);
    let mut actor = world.open();
    assert_eq!(world.followed, vec![1]);
    claude_message(&mut world, 1, "b", "", &["t1"]);
    world.hint(&mut actor);
    assert_eq!(
        chat(&actor.tail(10).unwrap()),
        [
            row("u-1", "user: go", "", false, ""),
            row("r-a", "agent: Looking.", "", true, ""),
            row("r-b", "agent: ", "t1 Running", false, ""),
        ]
    );

    // And again, with a tool running: its use is still a part of its row afterwards.
    drop(actor);
    let mut actor = world.open();
    let before = actor.tail(10).unwrap().latest_revision;
    // The tool's process is killed. The use that never came back reads interrupted on its
    // row, and the word of the Host about the end is the row that closes the turn.
    world.exits(1, None, Some(9));
    world.hint(&mut actor);
    assert_eq!(
        chat(&actor.tail(10).unwrap()),
        [
            row("u-1", "user: go", "", false, ""),
            row("r-a", "agent: Looking.", "", true, ""),
            row("r-b", "agent: ", "t1 Interrupted", false, ""),
            row(
                "n-1-turn-interrupted",
                "notice: turn-interrupted",
                "",
                false,
                "interrupted"
            ),
        ]
    );
    let changed: Vec<String> = chat(&actor.after(before, 10).unwrap())
        .into_iter()
        .map(|row| row.0)
        .collect();
    assert_eq!(changed, ["r-b", "n-1-turn-interrupted"]);
}

/// A committed log whose scan of one kind of book waits, or fails: as a disk under pressure
/// holds one read of a reading (issue 935).
struct Paced {
    inner: Box<dyn AgentLog>,
    /// The books whose scan waits this long.
    slow: (Kinds, std::time::Duration),
    /// The books whose scan fails.
    failing: Option<Kinds>,
}

impl Paced {
    fn is(kinds: Kinds, of: Kinds) -> bool {
        kinds.min >= of.min && kinds.max <= of.max
    }
}

impl AgentLog for Paced {
    fn append(&mut self, items: &[clarp_ports::log::NewItem]) -> Result<u64, LogError> {
        self.inner.append(items)
    }
    fn last_seq(&self) -> Result<u64, LogError> {
        self.inner.last_seq()
    }
    fn read_after(
        &self,
        after: u64,
        kinds: Kinds,
        limit: usize,
    ) -> Result<Vec<clarp_ports::log::Item>, LogError> {
        if self.failing.is_some_and(|failing| Self::is(kinds, failing)) {
            return Err(LogError::Storage("a read that fails".to_string()));
        }
        if after == 0 && Self::is(kinds, self.slow.0) {
            std::thread::sleep(self.slow.1);
        }
        self.inner.read_after(after, kinds, limit)
    }
    fn read_before(
        &self,
        before: u64,
        kinds: Kinds,
        limit: usize,
    ) -> Result<Vec<clarp_ports::log::Item>, LogError> {
        if self.failing.is_some_and(|failing| Self::is(kinds, failing)) {
            return Err(LogError::Storage("a read that fails".to_string()));
        }
        if before == u64::MAX && Self::is(kinds, self.slow.0) {
            std::thread::sleep(self.slow.1);
        }
        self.inner.read_before(before, kinds, limit)
    }
    fn find(&self, key: &str) -> Result<Option<clarp_ports::log::Item>, LogError> {
        self.inner.find(key)
    }
}

/// Issue 935: a glance whose scan of the goals waits is said by that step; one whose scan of the
/// artifacts fails stops in that step.
#[test]
fn a_slow_step_of_a_glance_is_its_own_and_a_failed_one_is_where_it_stopped() {
    let mut world = World::new("glance-steps");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    claude_message(&mut world, 1, "a", "Looking.", &["t1"]);
    world.hint(&mut actor);
    drop(actor);
    let codecs = standard_set("zstd").unwrap();
    let held = std::time::Duration::from_millis(300);
    let read = |failing: Option<Kinds>| Paced {
        inner: world
            .engine
            .read_committed(&world.profile.dir, codecs.clone())
            .unwrap(),
        slow: (kind::GOALS, held),
        failing,
    };

    let mut phases = clarp_actor::Phases::default();
    let now = world.now_ms;
    Actor::glance(
        world.profile.clone(),
        world.backend.clone(),
        Box::new(read(None)),
        now,
        &mut phases,
    )
    .unwrap();
    let goals = phases
        .done()
        .iter()
        .find(|(step, _)| *step == "goals")
        .map(|(_, took)| *took);
    assert!(goals.is_some_and(|took| took >= held), "{}", phases.said());

    let mut phases = clarp_actor::Phases::default();
    let failed = Actor::glance(
        world.profile.clone(),
        world.backend.clone(),
        Box::new(read(Some(kind::ARTIFACTS))),
        now,
        &mut phases,
    );
    assert!(failed.is_err());
    assert_eq!(phases.under_way(), Some("artifacts"));
}

/// Issue 935: an agent read from what its log committed, while its own thread still opens it,
/// shows the running turn and the conversation as its opening then shows them, and writes
/// nothing: the turn's id and start, the tools it showed, the rows and their revisions.
#[test]
fn a_glance_shows_the_running_turn_and_the_conversation_as_committed_and_writes_nothing() {
    let mut world = World::new("glance");
    world.engine = Box::new(clarp_store_sqlite::SqliteEngine::new());
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    claude_message(&mut world, 1, "a", "Looking.", &["t1"]);
    claude_returns(&mut world, 1, "t1", "a.txt", false);
    claude_message(&mut world, 1, "b", "", &["t2"]);
    world.hint(&mut actor);
    let was = actor.status().live.unwrap();
    // The Host goes while the turn runs.
    drop(actor);

    let codecs = standard_set("zstd").unwrap();
    let writer = world
        .engine
        .open(&world.profile.dir, codecs.clone())
        .unwrap();
    let committed = writer.last_seq().unwrap();
    let log = world
        .engine
        .read_committed(&world.profile.dir, codecs)
        .unwrap();
    let now = world.tick();
    let mut phases = clarp_actor::Phases::default();
    let mut glance = Actor::glance(
        world.profile.clone(),
        world.backend.clone(),
        log,
        now,
        &mut phases,
    )
    .unwrap();
    assert_eq!(
        writer.last_seq().unwrap(),
        committed,
        "a glance writes nothing"
    );
    assert!(
        world.followed.is_empty(),
        "nor is anything asked of the turn's shim"
    );
    let live = glance.status().live.unwrap();
    assert_eq!(
        (live.turn, live.started_at_ms, live.starting),
        (was.turn, was.started_at_ms, false),
        "the running turn, as the Host before had it"
    );
    let glanced_page = glance.tail(10).unwrap();
    let glanced_live = glance.shown_whole(now);
    drop(writer);

    // Its opening shows the same.
    let mut opened = world.open();
    let page = opened.tail(10).unwrap();
    assert_eq!(chat(&glanced_page), chat(&page));
    assert_eq!(glanced_page.latest_revision, page.latest_revision);
    let shown = opened.shown_whole(now);
    assert_eq!(glanced_live["turn"], shown["turn"]);
    assert_eq!(glanced_live["items"], shown["items"]);
    assert_eq!(glanced_live["epoch"], shown["epoch"]);
    assert!(
        glanced_live["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "{glanced_live}"
    );
}

#[test]
fn only_an_interrupted_turn_changes_what_its_tools_left_unfinished() {
    let mut world = World::new("message-rows-unfinished");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    claude_message(&mut world, 1, "a", "", &["t1"]);
    // The turn ends as done, and the tool never said what it gave back.
    world.says(
        1,
        r#"{"type":"result","subtype":"success","is_error":false,"result":""}"#,
    );
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(
        chat(&actor.tail(10).unwrap()),
        [
            row("u-1", "user: go", "", false, ""),
            row("r-a", "agent: ", "t1 Running", false, "completed"),
        ]
    );
}

/// The agent's lines as they stand: each line's id, what is said, and where it stands.
fn lines(actor: &Actor) -> Vec<(String, String, LineState)> {
    let lines = actor.speech().lines().iter();
    lines
        .map(|line| (line.id.clone(), line.text.clone(), line.state))
        .collect()
}

fn line(id: &str, text: &str, state: LineState) -> (String, String, LineState) {
    (id.to_string(), text.to_string(), state)
}

#[test]
fn what_a_reply_marks_for_the_ear_waits_to_be_spoken_and_goes_one_way() {
    let mut world = World::new("spoken");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    // A message whose answers are said aloud.
    let now = world.tick();
    let aloud = Message {
        speak: true,
        ..message("u-1", "go")
    };
    let (_, out) = actor.send(&aloud, Admission::Queue, now).unwrap();
    world.carry_out(&mut actor, out);
    assert!(actor.speech().lines().is_empty());

    // The agent says something for the eye and something for the ear, and calls a tool.
    // What it marked waits to be spoken from the moment the reply is in the conversation.
    claude_message(
        &mut world,
        1,
        "a",
        "Looking. <speak>I will look.</speak>",
        &["t1"],
    );
    let seen = world.hint(&mut actor);
    assert!(seen.changed.speech && seen.changed.conversation);
    assert_eq!(
        lines(&actor),
        [line("s-a-1", "I will look.", LineState::Queued)]
    );
    let queued = &actor.speech().lines()[0];
    assert_eq!(
        (queued.reply.as_str(), queued.turn, queued.first),
        ("r-a", 1, true)
    );

    // An engine takes it: one line of an agent at a time.
    let now = world.tick();
    let taken = actor.claim_line(now).unwrap().unwrap();
    assert_eq!(
        (taken.id.as_str(), taken.state),
        ("s-a-1", LineState::Speaking)
    );
    assert!(actor.claim_line(now).unwrap().is_none());
    let kore = ("gemini", "Kore");
    let begun = actor
        .line_begun("s-a-1", (41, "1000__maximus.mp3"), kore, Some(9), now)
        .unwrap()
        .unwrap();
    assert_eq!((begun.clip_id, begun.event_id), (Some(41), Some(9)));
    assert!(
        actor
            .line_begun("s-nothing", (42, "x.mp3"), kore, None, now)
            .unwrap()
            .is_none()
    );
    assert!(
        actor
            .line_begun("s-a-1", (42, "x.mp3"), kore, None, now)
            .unwrap()
            .is_none(),
        "a line has one clip"
    );

    // Meanwhile the turn goes on and says more for the ear: it waits behind the first.
    claude_returns(&mut world, 1, "t1", "a.txt", false);
    claude_message(&mut world, 1, "c", "<speak>One file.</speak> Done.", &[]);
    world.says(
        1,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Done."}"#,
    );
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(
        lines(&actor),
        [
            line("s-a-1", "I will look.", LineState::Speaking),
            line("s-c-1", "One file.", LineState::Queued),
        ]
    );
    assert!(actor.claim_line(world.tick()).unwrap().is_none());

    // The clip is whole, and the app says it played it.
    let now = world.tick();
    let said = |bytes| Said {
        bytes,
        provider: "cartesia",
        voice: "c-voice",
    };
    assert!(
        actor
            .line_ended("s-a-1", Some(40), Ok(said(1)), now)
            .unwrap()
            .is_none(),
        "ended by the one who made its clip, and by nobody else"
    );
    let spoken = actor
        .line_ended("s-a-1", Some(41), Ok(said(2_048)), now)
        .unwrap()
        .unwrap();
    assert_eq!(
        (spoken.state, spoken.bytes, spoken.provider.as_deref()),
        (LineState::Spoken, Some(2_048), Some("cartesia")),
        "the engine that spoke is the one that is written"
    );
    assert!(
        actor
            .line_ended("s-a-1", Some(41), Ok(said(1)), now)
            .unwrap()
            .is_none(),
        "over once"
    );
    let receipt =
        |line: &SpokenLine| (line.clip_id == Some(41)).then(|| line.played("play-ok", None));
    assert!(!actor.mirror_playback(receipt, now).unwrap());
    assert_eq!(actor.speech().by_clip(41).unwrap().played, None);

    // The next line is taken, and the Host goes away while it is being spoken, for long.
    let taken = actor.claim_line(world.tick()).unwrap().unwrap();
    assert_eq!(taken.id, "s-c-1");
    drop(actor);
    world.now_ms += 3 * 60 * 1_000;
    let mut actor = world.open();
    // What was spoken is still spoken; what was cut off long ago is not begun again.
    assert_eq!(
        lines(&actor),
        [
            line("s-a-1", "I will look.", LineState::Spoken),
            line("s-c-1", "One file.", LineState::Failed),
        ]
    );
    assert_eq!(actor.speech().lines()[1].error.as_deref(), Some(CUT_OFF));
    assert!(actor.mirror_playback(receipt, world.tick()).unwrap());
    drop(actor);
    let actor = world.open();
    assert_eq!(
        actor.speech().by_clip(41).unwrap().played.as_deref(),
        Some("play-ok")
    );
    // What is in the conversation is as it was: speech is beside it, not in it.
    assert_eq!(
        chat(&actor.tail(10).unwrap())
            .iter()
            .map(|row| row.0.as_str())
            .collect::<Vec<_>>(),
        ["u-1", "r-a", "r-c"]
    );
}

#[test]
fn a_line_cut_off_a_moment_ago_waits_again_and_a_stop_takes_back_what_waits() {
    let mut world = World::new("spoken-again");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    let now = world.tick();
    let aloud = Message {
        speak: true,
        ..message("u-1", "go")
    };
    let (_, out) = actor.send(&aloud, Admission::Queue, now).unwrap();
    world.carry_out(&mut actor, out);
    let said = "<speak>First part.</speak> And <speak>second part.</speak>";
    claude_message(&mut world, 1, "a", said, &[]);
    world.hint(&mut actor);
    assert_eq!(
        lines(&actor),
        [
            line("s-a-1", "First part.", LineState::Queued),
            line("s-a-2", "second part.", LineState::Queued),
        ]
    );
    // An engine takes the first, and the Host is started again a moment later.
    actor.claim_line(world.tick()).unwrap().unwrap();
    drop(actor);
    let mut actor = world.open();
    assert_eq!(
        lines(&actor),
        [
            line("s-a-1", "First part.", LineState::Queued),
            line("s-a-2", "second part.", LineState::Queued),
        ],
        "begun a moment ago: it waits again"
    );
    // Whoever had it before the Host went cannot end it now: it is not theirs any more.
    let taken = actor.claim_line(world.tick()).unwrap().unwrap();
    let now = world.tick();
    actor
        .line_begun(&taken.id, (7, "7__a.mp3"), ("gemini", "Kore"), None, now)
        .unwrap()
        .unwrap();
    assert!(
        actor
            .line_ended(&taken.id, None, Err("from before"), now)
            .unwrap()
            .is_none()
    );
    // And the Host is opened once more, a moment later: it waits again, without that clip.
    drop(actor);
    let mut actor = world.open();
    assert_eq!(actor.speech().lines()[0].clip_id, None);
    // The user stops the agent: nothing more of what it had to say is spoken.
    let (_, out) = actor.stop("user", world.tick()).unwrap();
    assert!(out.changed.speech);
    world.carry_out(&mut actor, out);
    assert_eq!(
        lines(&actor),
        [
            line("s-a-1", "First part.", LineState::Dropped),
            line("s-a-2", "second part.", LineState::Dropped),
        ]
    );
    assert!(actor.claim_line(world.tick()).unwrap().is_none());
    // A Host that comes back a week later has forgotten them; its log has not.
    drop(actor);
    world.now_ms += KEPT_FOR_MS + 1;
    let actor = world.open();
    assert!(actor.speech().lines().is_empty());
    drop(actor);

    // What still waits when a Host comes back after an hour is not spoken any more.
    let mut late = World::new("spoken-late");
    late.backend = Arc::new(Claude::new());
    let mut actor = late.open();
    let now = late.tick();
    let (_, out) = actor.send(&aloud, Admission::Queue, now).unwrap();
    late.carry_out(&mut actor, out);
    claude_message(&mut late, 1, "a", "<speak>Too late.</speak>", &[]);
    late.hint(&mut actor);
    drop(actor);
    late.now_ms += 60 * 60 * 1_000;
    let mut actor = late.open();
    assert_eq!(
        lines(&actor),
        [line("s-a-1", "Too late.", LineState::Dropped)]
    );
    assert!(actor.claim_line(late.tick()).unwrap().is_none());

    // A message whose answers are not said aloud: what its replies mark is read, not heard.
    let mut quiet = World::new("spoken-quiet");
    quiet.backend = Arc::new(Claude::new());
    let mut actor = quiet.open();
    quiet.send(&mut actor, "u-1", "go", Admission::Queue);
    claude_message(&mut quiet, 1, "a", "<speak>Not aloud.</speak>", &[]);
    let seen = quiet.hint(&mut actor);
    assert!(!seen.changed.speech && actor.speech().lines().is_empty());
}

/// Two messages, the second sent while the first turn runs; a tool call; replies in pieces.
#[test]
fn a_chat_read_without_automation_is_counted_in_what_is_left() {
    let mut world = World::new("folded");
    let mut actor = world.open();
    // Six turns: every second one is the Host's own routine, and its rows carry that.
    for n in 1..=6u64 {
        let origin = if n % 2 == 0 {
            Origin::Trigger {
                name: "heartbeat".to_string(),
            }
        } else {
            Origin::User
        };
        let sent = Message {
            origin,
            ..message(&format!("u-{n}"), &format!("message {n}"))
        };
        let now = world.tick();
        let (_, out) = actor.send(&sent, Admission::Queue, now).unwrap();
        world.carry_out(&mut actor, out);
        world.says(n, &format!("answer {n}"));
        world.exits(n, Some(0), None);
        world.hint(&mut actor);
    }
    let ids = |page: &clarp_actor::conversation::Page| {
        page.entries
            .iter()
            .map(|version| version.entry.id().to_string())
            .collect::<Vec<_>>()
    };
    let without = Which::WithoutAutomated;
    assert_eq!(
        ids(&actor.tail(100).unwrap()).len(),
        12,
        "everything is there"
    );
    let newest = actor.tail_of(4, without).unwrap();
    assert_eq!(
        ids(&newest),
        vec!["u-3", "r-3-1", "u-5", "r-5-1"],
        "a page is full of what is left, not thinned out"
    );
    assert!(newest.has_more);
    let older = actor.before_of("u-3", 4, without).unwrap().unwrap();
    assert_eq!(ids(&older), vec!["u-1", "r-1-1"]);
    assert!(!older.has_more);
    // Before a row that is itself left out: what is left before it.
    let around = actor.before_of("u-4", 1, without).unwrap().unwrap();
    assert_eq!(ids(&around), vec!["r-3-1"]);
    assert!(around.has_more);

    // Catching up gives what is left once, in order, and ends at the head: what is left out
    // is passed over, not read again.
    let mut cursor = 0;
    let mut caught = Vec::new();
    loop {
        let page = actor.after_of(cursor, 2, without).unwrap();
        caught.extend(ids(&page));
        assert!(page.latest_revision >= cursor);
        cursor = page.latest_revision;
        if !page.has_more {
            break;
        }
    }
    let mut once = Vec::new();
    for id in &caught {
        if !once.contains(id) {
            once.push(id.clone());
        }
    }
    assert_eq!(
        once,
        vec!["u-1", "r-1-1", "u-3", "r-3-1", "u-5", "r-5-1"],
        "{caught:?}"
    );
    assert_eq!(cursor, actor.head_revision());
    // The rows of a routine turn say whose turn it was.
    let all = actor.tail(100).unwrap();
    let reply = all
        .entries
        .iter()
        .find(|row| row.entry.id() == "r-2-1")
        .unwrap();
    assert_eq!(reply.entry.origin_name(), "heartbeat");
}

fn a_working_day() -> Vec<Event> {
    vec![
        Event::Send("u-1", "go"),
        Event::Says(1, r#"{"session": "s1"}"#),
        Event::Says(1, "Let me look."),
        Event::Send("u-2", "and again"),
        Event::Says(
            1,
            r#"{"tool": "Bash", "id": "t1", "input": {"command": "ls"}}"#,
        ),
        Event::Says(1, r#"{"done": "t1", "output": "a.txt"}"#),
        Event::Says(1, "One file."),
        Event::Says(1, "Done."),
        Event::Exits(1),
        Event::Says(2, r#"{"session": "s2"}"#),
        Event::Says(2, "Second answer."),
        Event::Exits(2),
    ]
}

/// Where the server dies during a day, and how.
#[derive(Clone, Copy, Debug)]
struct Crash {
    /// The server dies while it handles this event...
    at: usize,
    /// ...after it wrote its log and before it did what it had decided to do.
    before_acting: bool,
    /// How many of the following events happen while it is down.
    down_for: usize,
}

/// The schedule's storage port sees both agents' disks, but only this agent may be opened.
struct DayLogEngine {
    inner: MemEngine,
    owned: PathBuf,
}

impl LogEngine for DayLogEngine {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn open(&self, agent_dir: &Path, codecs: CodecSet) -> Result<Box<dyn AgentLog>, LogError> {
        assert_eq!(
            agent_dir,
            self.owned.as_path(),
            "only this agent's log is opened"
        );
        self.inner.open(agent_dir, codecs)
    }
}

struct Day {
    conversation: Vec<(String, String)>,
    changes: Vec<Versioned>,
    checkpoints: Vec<[u64; 2]>,
    caught_up: Vec<Versioned>,
    took: Vec<u64>,
    last_outcome: Option<Outcome>,
    backend_session: Option<String>,
    idle: bool,
    turned_away: u32,
}

fn live_through(events: &[Event], crash: Option<Crash>) -> Day {
    let mut world = World::new("day");
    let engine = MemEngine::new();
    let mut other = engine
        .open(&world.root.join("agents/a2"), standard_set("zstd").unwrap())
        .unwrap();
    // Both agents can have a turn 1 and a message u-1, each with its own words.
    let foreign = Entry::Message(message("u-1", "only in the other chat"))
        .to_item(1_000)
        .unwrap()
        .in_turn(1);
    other.append(&[foreign]).unwrap();
    let foreign = other.read_after(0, Kinds::ALL, usize::MAX).unwrap();
    world.engine = Box::new(DayLogEngine {
        inner: engine,
        owned: world.profile.dir.clone(),
    });
    let journal = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let mut checkpoints = vec![[0; 2]; events.len()];
    let mut saved = None;
    let mut actor = Some(world.open());
    let mut down_left = 0usize;
    for (at, event) in events.iter().enumerate() {
        if actor.is_none() {
            // Only a tool that is running can do anything while the server is down. A message
            // cannot be sent to a server that is not there, and a tool that was never started
            // prints nothing: for either, the server has to come back first.
            let possible_while_down = match event {
                Event::Send(..) => false,
                Event::Says(turn, _) | Event::Exits(turn) => world.shims.contains_key(turn),
            };
            if down_left == 0 || !possible_while_down {
                actor = Some(world.open());
            } else {
                down_left -= 1;
            }
        }
        let crash_here = crash.filter(|crash| crash.at == at);
        let asked = match (event, actor.as_mut()) {
            (Event::Send(id, text), Some(actor)) => {
                let now = world.tick();
                let (_, out) = actor
                    .send(&message(id, text), Admission::Queue, now)
                    .unwrap();
                Some(out)
            }
            (Event::Send(..), None) => unreachable!("the server was brought back for a message"),
            (Event::Says(turn, line), actor) => {
                world.says(*turn, line);
                let now = world.tick();
                actor.map(|actor| actor.spool_changed(now).unwrap())
            }
            (Event::Exits(turn), actor) => {
                world.exits(*turn, Some(0), None);
                let now = world.tick();
                actor.map(|actor| actor.spool_changed(now).unwrap())
            }
        };
        let Some(out) = asked else {
            continue;
        };
        let running = actor.as_mut().unwrap();
        let before = running.head_revision();
        if !crash_here.is_some_and(|crash| crash.before_acting) {
            world.carry_out(running, out);
        }
        let after = running.head_revision();
        checkpoints[at] = [after, before];
        if let Some(crash) = crash_here {
            // Read what the client and the journal hold before dropping the actor.
            let seq = journal.last_seq().unwrap();
            let prefix = journal.read_after(0, Kinds::ALL, usize::MAX).unwrap();
            saved = Some((running.head_revision(), seq, prefix));
            actor = None;
            down_left = crash.down_for;
        }
    }
    let actor = match actor {
        Some(actor) => actor,
        None => world.open(),
    };
    let status = actor.status();
    let records = journal.read_tail(Kinds::ALL, usize::MAX).unwrap();
    let head = journal.last_seq().unwrap();
    assert!(
        records.iter().map(|item| item.seq).eq(1..=head),
        "{crash:?}: the journal positions are consecutive through its head"
    );
    let messages: Vec<_> = records
        .iter()
        .filter(|item| item.kind == kind::MESSAGE)
        .map(|item| (item.turn, item.key.as_deref()))
        .collect();
    assert_eq!(
        messages,
        [(Some(1), Some("u-1")), (Some(2), Some("u-2"))],
        "{crash:?}: each message has one row in its owner's log"
    );
    assert_eq!(
        other.read_after(0, Kinds::ALL, usize::MAX).unwrap(),
        foreign,
        "{crash:?}: the other agent's log was untouched"
    );

    let mut changes = actor.tail(1_000).unwrap().entries;
    let conversation = shown_rows(&changes);
    changes.sort_by_key(|row| row.revision);
    assert!(
        changes
            .windows(2)
            .all(|pair| pair[0].revision < pair[1].revision),
        "{crash:?}: final rows have distinct, increasing revisions"
    );
    let mut caught_up = Vec::new();
    if let Some((revision, seq, prefix)) = saved {
        let (kept, newer) = records.split_at(usize::try_from(seq).unwrap());
        assert_eq!(kept, prefix, "{crash:?}: restart preserved every old event");
        assert_eq!(
            journal.read_after(seq, Kinds::ALL, usize::MAX).unwrap(),
            newer,
            "{crash:?}: journal catch-up returns exactly the events after the saved position"
        );
        let page = actor.after(revision, 1_000).unwrap();
        let first_new = changes.partition_point(|row| row.revision <= revision);
        assert!(!page.has_more, "{crash:?}: the catch-up page is complete");
        assert_eq!(
            page.latest_revision,
            actor.head_revision(),
            "{crash:?}: the client's cursor reaches the head"
        );
        // History places a standalone tool row at its first timestamp. Catch-up can see
        // only the later version, so check the version and its payload apart from placement.
        let versions = |rows: &[Versioned]| {
            rows.iter()
                .cloned()
                .map(|row| Versioned { ts_ms: 0, ..row })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            versions(&page.entries),
            versions(&changes[first_new..]),
            "{crash:?}: client catch-up returns the newer rows in revision order"
        );
        caught_up = page.entries;
    }
    Day {
        conversation,
        changes,
        checkpoints,
        caught_up,
        took: world.took.clone(),
        last_outcome: status.last.map(|turn| turn.outcome),
        backend_session: status.backend_session,
        idle: status.live.is_none() && status.waiting.is_empty(),
        turned_away: world.turned_away,
    }
}

#[test]
fn a_day_without_a_restart_is_what_it_should_be() {
    let day = live_through(&a_working_day(), None);
    assert_eq!(
        day.conversation,
        vec![
            pair("u-1", "user: go"),
            pair("r-1-1", "agent: Let me look."),
            pair("t1", "Bash Ok Some(\"a.txt\")"),
            pair("r-1-2", "agent: One file.\nDone."),
            // Said while the first turn ran: it enters when its own turn starts (issue 491).
            pair("u-2", "user: and again"),
            pair("r-2-1", "agent: Second answer."),
        ]
    );
    assert_eq!(day.took, vec![1, 2]);
    assert_eq!(day.last_outcome, Some(Outcome::Completed));
    assert_eq!(day.backend_session.as_deref(), Some("s2"));
    assert!(day.idle);
    // The tool call is in the conversation once, as it ended.
    assert!(
        day.conversation
            .iter()
            .filter(|(id, _)| id == "t1")
            .all(|(_, says)| says.contains(&format!("{:?}", ToolStatus::Ok)))
    );
}

/// What the client sees on either day, apart from each run's clock and revision numbers.
fn day_contents(rows: &[Versioned]) -> Vec<Versioned> {
    fn clear_tool_times(tool: &mut clarp_kernel::conversation::ToolCall) {
        tool.started_at_ms = 0;
        tool.ended_at_ms = tool.ended_at_ms.map(|_| 0);
    }

    let mut rows = rows.to_vec();
    for row in &mut rows {
        row.revision = 0;
        row.ts_ms = 0;
        match &mut row.entry {
            Entry::Message(message) => message.sent_at_ms = message.sent_at_ms.map(|_| 0),
            Entry::Tool(tool) => clear_tool_times(tool),
            _ => {}
        }
        for tool in &mut row.tools {
            clear_tool_times(tool);
        }
        if let Some(end) = &mut row.turn {
            end.started_at_ms = end.started_at_ms.map(|_| 0);
            end.ended_at_ms = 0;
        }
    }
    rows
}

// Rule 3: the schedule checks message ownership across two logs. It has no other fact stores.
// Rule 5: the storage port checks access scope, while this fixed-size day cannot measure scaling.
#[test]
fn a_restart_at_any_point_of_the_day_loses_nothing_and_repeats_nothing() {
    let events = a_working_day();
    let calm = live_through(&events, None);
    let mut tried = 0;
    for at in 0..events.len() {
        for before_acting in [false, true] {
            for down_for in 0..=3 {
                let crash = Crash {
                    at,
                    before_acting,
                    down_for,
                };
                let day = live_through(&events, Some(crash));
                assert_eq!(
                    day.conversation, calm.conversation,
                    "{crash:?}: the conversation is the one of a day without a restart"
                );
                assert_eq!(
                    day.took, calm.took,
                    "{crash:?}: every turn ran, and ran once"
                );
                // Revisions and timestamps can differ when recovery drains several spool
                // records together. Compare the visible changes from the same step of each day.
                let calm_revision = calm.checkpoints[at][usize::from(before_acting)];
                let first_new = calm
                    .changes
                    .partition_point(|row| row.revision <= calm_revision);
                assert_eq!(
                    day_contents(&day.caught_up),
                    day_contents(&calm.changes[first_new..]),
                    "{crash:?}: client catch-up shows the same changes as on the calm day"
                );
                assert_eq!(day.last_outcome, calm.last_outcome, "{crash:?}");
                assert_eq!(day.backend_session, calm.backend_session, "{crash:?}");
                assert!(day.idle, "{crash:?}: nothing is left running or waiting");
                assert_eq!(
                    day.turned_away, 0,
                    "{crash:?}: no second shim was started for a turn that had one"
                );
                tried += 1;
            }
        }
    }
    assert_eq!(tried, events.len() * 2 * 4);
}

#[test]
fn a_restart_rejoins_a_running_turn_and_starts_one_that_no_shim_took() {
    // A turn that was decided, with the server gone before any shim took it: started on return.
    let mut world = World::new("rejoin");
    let mut actor = world.open();
    let now = world.tick();
    let (_, lost) = actor
        .send(&message("u-1", "go"), Admission::Queue, now)
        .unwrap();
    assert!(matches!(&lost.actions[..], [Action::Launch(_)]));
    drop(actor);
    let mut actor = world.open();
    assert_eq!(world.took, vec![1], "the turn is started after the restart");
    assert!(world.followed.is_empty());

    // A turn that a shim has: followed on return, not started again, and nothing is repeated.
    world.says(1, "Working on");
    world.hint(&mut actor);
    drop(actor);
    world.says(1, "it.");
    let actor = world.open();
    assert_eq!(world.took, vec![1]);
    assert_eq!(world.followed, vec![1]);
    assert_eq!(
        shown(&actor),
        vec![
            pair("u-1", "user: go"),
            pair("r-1-1", "writing: Working on\nit.")
        ],
        "what was written while the server was away is there, once"
    );
    // The revisions go on above what the server before this one had given out.
    assert!(
        actor.tail(10).unwrap().entries[1].revision > actor.tail(10).unwrap().entries[0].revision
    );

    // A stop that was decided and maybe never heard is told again.
    let mut actor = actor;
    let now = world.tick();
    let (_, unheard) = actor.stop("peter", now).unwrap();
    assert!(matches!(&unheard.actions[..], [Action::Stop { .. }]));
    drop(actor);
    let actor = world.open();
    assert_eq!(
        world.stopped,
        vec![1],
        "the stop reaches the shim after the restart"
    );
    assert!(actor.status().live.unwrap().stopping);
}

#[test]
fn an_agent_that_arrives_from_another_host_brings_its_conversation_and_goes_on_in_it() {
    let mut world = World::new("import");
    let mut actor = world.open();
    let came = |id: &str, role: &str, text: &str, ts_ms: i64| ImportedRow {
        id: id.to_string(),
        ts_ms,
        row: serde_json::json!({"id": id, "role": role, "text": text, "revision": 812}),
    };
    let now = world.tick();
    let (taken, out) = actor
        .import(
            "http://source-host:7682",
            Some("sess-from-before".to_string()),
            vec![
                came("u-old", "user", "what we spoke of", 100),
                came("live-old", "assistant", "the answer back then", 200),
            ],
            now,
        )
        .unwrap();
    assert_eq!(taken, Ok(2));
    assert!(out.changed.conversation && out.actions.is_empty());
    assert_eq!(
        shown(&actor),
        vec![
            pair("u-old", "from before, user: what we spoke of"),
            pair("live-old", "from before, assistant: the answer back then"),
        ]
    );
    assert_eq!(
        actor.status().backend_session.as_deref(),
        Some("sess-from-before")
    );

    // The next message goes on in the tool's own session after the handoff.
    let (resumed, out) = actor.resume("user", world.tick()).unwrap();
    assert!(resumed && out.actions.is_empty());
    let now = world.tick();
    let (_, out) = actor
        .send(&message("u-new", "and now?"), Admission::Queue, now)
        .unwrap();
    let Action::Launch(order) = &out.actions[0] else {
        panic!("the message launches a turn");
    };
    assert_eq!(order.turn, TurnId(1));
    world.carry_out(&mut actor, out);
    world.says(1, "Here we are again.");
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    let rows = shown(&actor);
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[2], pair("u-new", "user: and now?"));
    assert_eq!(rows[3], pair("r-new-1", "agent: Here we are again."));
    let page = actor.tail(10).unwrap();
    assert!(
        page.entries
            .windows(2)
            .all(|pair| pair[0].revision < pair[1].revision),
        "old rows and new ones are in one order"
    );

    // It arrives once. A second arrival, or one after it has worked here, is refused.
    let now = world.tick();
    let (again, _) = actor.import("elsewhere", None, Vec::new(), now).unwrap();
    assert!(again.is_err());
    // And all of it is there after a restart.
    drop(actor);
    let actor = world.open();
    assert_eq!(shown(&actor), rows);
    assert_eq!(
        actor.status().backend_session.as_deref(),
        Some("sess-from-before")
    );
}

/// The pool of a tool's accounts, as a test holds it: it writes down what it is told, and says
/// that a turn that failed on its account waits.
#[derive(Default)]
struct Pool {
    told: std::sync::Mutex<Vec<String>>,
}

impl Pool {
    fn told(&self) -> Vec<String> {
        self.told.lock().unwrap().clone()
    }
}

impl clarp_actor::Pooled for Pool {
    fn failed(&self, turn: TurnId, plan: bool, resets_at_ms: Option<i64>, _now_ms: i64) -> bool {
        let said = match resets_at_ms {
            None => format!("turn {} failed on its account, plan: {plan}", turn.0),
            Some(at) => format!(
                "turn {} failed on its account, plan: {plan}, resets at {at}",
                turn.0
            ),
        };
        self.told.lock().unwrap().push(said);
        true
    }

    fn stopped(&self, _now_ms: i64) {
        self.told.lock().unwrap().push("stopped".to_string());
    }
}

#[test]
fn a_turn_the_pool_holds_for_its_plan_waits_and_ends_with_what_the_provider_said() {
    let mut world = World::new("pool-plan");
    world.profile.accounts = clarp_kernel::recovery::Accounts::Select;
    let mut actor = world.open();
    let pool = Arc::new(Pool::default());
    actor.pooled(pool.clone());
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    // The provider refuses: the account's plan does not offer the model.
    let refused = "This model is not available on your current plan";
    world.write(1, Line::Err(refused.to_string()));
    world.exits(1, Some(1), None);
    world.hint(&mut actor);
    // The pool was asked, and told that it is the plan. It says the turn waits: it does,
    // and nothing in the conversation says that it failed.
    assert_eq!(
        pool.told(),
        vec!["turn 1 failed on its account, plan: true"]
    );
    let waits = actor.waits_for_an_account();
    assert!(
        waits.is_some_and(|(turn, _)| turn == TurnId(1)),
        "{waits:?}"
    );
    assert_eq!(actor.status().last, None);
    assert_eq!(shown(&actor), vec![pair("u-1", "user: go")]);
    // It waits for its model, not for usage: so its state says from the first (issue 720).
    let live = actor.status().live.expect("the turn waits");
    assert!(live.waits_for_its_model.is_some(), "{live:?}");

    // No account's plan offers the model, the pool finds: the turn ends, with what the
    // provider said of its own.
    let now = world.tick();
    let out = actor.end_waiting(now).unwrap();
    world.carry_out(&mut actor, out);
    let status = actor.status();
    let last = status.last.expect("the turn is over");
    assert!(
        matches!(&last.outcome, Outcome::Failed { reason, kind } if reason == refused && kind == "account_plan"),
        "{:?}",
        last.outcome
    );
    assert_eq!((status.live, actor.waits_for_an_account()), (None, None));
    let rows = shown(&actor);
    assert!(
        rows.iter().any(|(_, says)| says.starts_with("notice:")),
        "a row says why: {rows:#?}"
    );
    assert_eq!(world.took, vec![1], "it was not run a second time");
    // Asked once more, with nothing waiting: nothing happens.
    let now = world.tick();
    let again = actor.end_waiting(now).unwrap();
    assert!(again.actions.is_empty() && !again.changed.status);
    // And the next message runs.
    world.send(&mut actor, "u-2", "and this", Admission::Queue);
    assert_eq!(world.took, vec![1, 2]);
}

/// A turn whose tool refuses it with the account's five-hour window spent, and says when the
/// window begins anew: what happens to it on a Host that treats accounts this way. When it
/// was refused, and when the account resets.
fn out_of_usage(world: &mut World, actor: &mut Actor) -> (i64, i64) {
    out_of_usage_until(world, actor, "u-1", 5 * 3_600_000)
}

/// The same, for this message, with the account out for so long from now.
fn out_of_usage_until(world: &mut World, actor: &mut Actor, id: &str, out_ms: i64) -> (i64, i64) {
    world.send(actor, id, "go", Admission::Queue);
    let resets = world.now_ms + out_ms;
    let words = "You've hit your 5-hour limit · resets 6:27pm (Europe/Oslo)";
    let turn = *world.took.last().expect("the turn was launched");
    world.says(
        turn,
        &serde_json::json!({ "fail": words, "out_until_ms": resets }).to_string(),
    );
    world.exits(turn, Some(1), None);
    let refused_at = world.now_ms;
    world.hint(actor);
    (refused_at, resets)
}

#[test]
fn a_turn_whose_account_resets_at_a_time_it_was_told_waits_until_then_where_it_may() {
    use clarp_kernel::recovery::{self, Accounts};

    // A Host that follows the login: the turn waits until a minute after the reset, and
    // is taken up then by itself, however long that is.
    let mut world = World::new("out-until-follow");
    world.profile.accounts = Accounts::Follow;
    let mut actor = world.open();
    let (_, resets) = out_of_usage(&mut world, &mut actor);
    let taken_up = resets + recovery::RESET_MARGIN_MS;
    assert_eq!(actor.retry_at(), Some(taken_up));
    assert_eq!(actor.waits_until_reset(), Some(resets));
    assert_eq!(actor.status().last, None);
    assert_eq!(shown(&actor), vec![pair("u-1", "user: go")]);
    let early = actor.retry_due(taken_up - 1).unwrap();
    assert!(early.actions.is_empty(), "{:?}", early.actions);
    let out = actor.retry_due(taken_up).unwrap();
    assert!(
        matches!(&out.actions[..], [Action::Launch(order)] if order.turn == TurnId(1) && order.attempt == 2),
        "{:?}",
        out.actions
    );
    world.carry_out(&mut actor, out);
    world.says(1, r#"{"reply": "Done."}"#);
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(
        actor.status().last.map(|last| last.outcome),
        Some(Outcome::Completed)
    );
    assert_eq!(world.took, vec![1, 1]);

    // A Host that runs the selector: the pool is told when the account resets, and the
    // turn's own wait lasts until then and the pool's margin.
    let mut world = World::new("out-until-select");
    world.profile.accounts = Accounts::Select;
    let mut actor = world.open();
    let pool = Arc::new(Pool::default());
    actor.pooled(pool.clone());
    let (refused_at, resets) = out_of_usage(&mut world, &mut actor);
    assert_eq!(
        pool.told(),
        vec![format!(
            "turn 1 failed on its account, plan: false, resets at {resets}"
        )]
    );
    assert_eq!(actor.waits_until_reset(), Some(resets));
    let until = actor.retry_at().expect("the turn waits");
    assert_eq!(
        until,
        recovery::pool_wait_until(Some(resets), refused_at) + 300_000
    );
    assert!(until > resets);

    // A Host that waits for no account: the turn ends at once, and the row under the
    // message says when the account resets, with the tool's own words below.
    let mut world = World::new("out-until-none");
    let mut actor = world.open();
    let (refused_at, resets) = out_of_usage(&mut world, &mut actor);
    assert_eq!(actor.retry_at(), None);
    let last = actor.status().last.expect("the turn is over");
    assert!(
        matches!(&last.outcome, Outcome::Failed { kind, .. } if kind == "usage_limit"),
        "{:?}",
        last.outcome
    );
    let row = actor
        .tail(1_000)
        .unwrap()
        .entries
        .iter()
        .find_map(|version| match &version.entry {
            Entry::Notice(notice) => Some(notice.text.clone()),
            _ => None,
        })
        .expect("a row says why");
    let resets = clarp_kernel::failures::Resets {
        at_ms: resets,
        said_at_ms: refused_at,
    };
    let sentence = clarp_kernel::failures::with_reset("Usage limit reached", Some(resets));
    assert!(sentence.contains(" · resets "), "{sentence}");
    assert_eq!(
        row,
        format!("{sentence}.\n\nYou've hit your 5-hour limit · resets 6:27pm (Europe/Oslo)")
    );
    // A reset that is over, or further than a week, is no reset to tell: the row says none.
    for (id, out_ms) in [("u-2", -3_600_000), ("u-3", 9 * 86_400_000)] {
        out_of_usage_until(&mut world, &mut actor, id, out_ms);
        let row = actor
            .tail(1_000)
            .unwrap()
            .entries
            .iter()
            .rev()
            .find_map(|version| match &version.entry {
                Entry::Notice(notice) => Some(notice.text.clone()),
                _ => None,
            })
            .expect("a row says why");
        assert_eq!(
            row,
            "Usage limit reached.\n\nYou've hit your 5-hour limit · resets 6:27pm (Europe/Oslo)",
            "{id}"
        );
    }
}

#[test]
fn a_turn_that_is_stopped_for_its_account_waits_and_is_taken_up() {
    let mut world = World::new("pool-stop");
    world.profile.accounts = clarp_kernel::recovery::Accounts::Select;
    let mut actor = world.open();
    let pool = Arc::new(Pool::default());
    actor.pooled(pool.clone());
    // Nothing runs: the pool is told so at once.
    let now = world.tick();
    let out = actor.stop_for_an_account(now).unwrap();
    assert!(out.actions.is_empty());
    assert_eq!(pool.told(), vec!["stopped"]);

    // A turn runs. The account its tool runs on is out for another agent's turn: it is
    // stopped, and the pool is told only when its process is gone.
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.says(1, r#"{"session": "s1"}"#);
    world.hint(&mut actor);
    let now = world.tick();
    let out = actor.stop_for_an_account(now).unwrap();
    assert!(matches!(
        &out.actions[..],
        [Action::Stop {
            turn: TurnId(1),
            ..
        }]
    ));
    world.carry_out(&mut actor, out);
    assert_eq!((world.stopped.clone(), pool.told().len()), (vec![1], 1));
    world.exits(1, None, Some(15));
    world.hint(&mut actor);
    assert_eq!(pool.told(), vec!["stopped", "stopped"]);
    // The turn did not end: it waits for an account, and its conversation says nothing of a
    // failure.
    let waits = actor.waits_for_an_account();
    assert!(
        waits.is_some_and(|(turn, _)| turn == TurnId(1)),
        "{waits:?}"
    );
    assert_eq!(actor.status().last, None);
    assert_eq!(shown(&actor), vec![pair("u-1", "user: go")]);

    // The pool takes it up: its next attempt is launched.
    let now = world.tick();
    let out = actor.login_changed(now).unwrap();
    assert!(
        matches!(&out.actions[..], [Action::Launch(order)] if order.turn == TurnId(1) && order.attempt == 2),
        "{:?}",
        out.actions
    );
    world.carry_out(&mut actor, out);
    world.says(1, r#"{"reply": "Done."}"#);
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(
        actor.status().last.map(|last| last.outcome),
        Some(Outcome::Completed)
    );
    // A turn that completed all the same before the stop reached it is over, not waiting.
    world.send(&mut actor, "u-2", "again", Admission::Queue);
    let now = world.tick();
    let out = actor.stop_for_an_account(now).unwrap();
    world.carry_out(&mut actor, out);
    world.says(2, r#"{"reply": "Done before the stop."}"#);
    world.exits(2, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(actor.waits_for_an_account(), None);
    assert_eq!(
        actor.status().last.map(|last| last.outcome),
        Some(Outcome::Completed)
    );
}

#[test]
fn what_became_of_the_turn_of_a_message_is_told_by_the_messages_id() {
    let mut world = World::new("fate");
    let mut actor = world.open();
    let fate = |actor: &Actor, id: &str| actor.fate_of(id).unwrap();
    // A message nobody sent has no turn.
    assert_eq!(fate(&actor, "u-0"), TurnFate::Unknown);

    // One that runs, and two that were left for later and wait behind it.
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.send(&mut actor, "u-2", "then this", Admission::Later);
    world.send(&mut actor, "u-3", "and this", Admission::Later);
    assert_eq!(fate(&actor, "u-1"), TurnFate::Runs);
    assert_eq!(fate(&actor, "u-2"), TurnFate::Waits);
    assert_eq!(fate(&actor, "u-3"), TurnFate::Waits);
    // One that is taken back before its turn began is gone: it will never run.
    let now = world.tick();
    let (was_waiting, out) = actor.withdraw(TurnId(3), "peter", now).unwrap();
    assert!(was_waiting);
    world.carry_out(&mut actor, out);
    assert_eq!(fate(&actor, "u-3"), TurnFate::Gone);

    // The turn answers and ends: how it ended, the row that closed it, what that row
    // says, and when.
    world.says(1, "the answer");
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    let end = actor.end_of("u-1").unwrap().unwrap();
    assert_eq!(
        fate(&actor, "u-1"),
        TurnFate::Ended {
            status: "completed".to_string(),
            closes: end.closes.clone(),
            text: "the answer".to_string(),
            ended_at_ms: end.ended_at_ms,
        }
    );
    assert_ne!(
        end.closes, "u-1",
        "the answer closed the turn, not its message"
    );
    // What waited runs now.
    assert_eq!(fate(&actor, "u-2"), TurnFate::Runs);

    // A turn that fails is told with the words that stand under its message, and one that
    // ends with nothing said left nothing.
    world.says(2, r#"{"fail": "the model said no"}"#);
    world.exits(2, Some(1), None);
    world.hint(&mut actor);
    let TurnFate::Ended { status, text, .. } = fate(&actor, "u-2") else {
        panic!("the turn that failed is over");
    };
    assert_eq!(status, "failed");
    assert!(text.contains("the model said no"), "{text}");
    world.send(&mut actor, "u-4", "say nothing", Admission::Queue);
    world.says(4, r#"{"activity": "thinking"}"#);
    world.exits(4, Some(0), None);
    world.hint(&mut actor);
    let TurnFate::Ended {
        status,
        closes,
        text,
        ..
    } = fate(&actor, "u-4")
    else {
        panic!("the turn that said nothing is over");
    };
    assert_eq!(
        (status.as_str(), closes.as_str(), text.as_str()),
        ("completed", "u-4", "")
    );

    // A turn that is stopped ends with no words of its own.
    world.send(&mut actor, "u-5", "go on", Admission::Queue);
    let now = world.tick();
    let (told, out) = actor.stop("peter", now).unwrap();
    assert_eq!(told, 1);
    world.carry_out(&mut actor, out);
    assert_eq!(
        fate(&actor, "u-5"),
        TurnFate::Runs,
        "until the tool is gone"
    );
    world.exits(5, None, Some(15));
    world.hint(&mut actor);
    let TurnFate::Ended { status, text, .. } = fate(&actor, "u-5") else {
        panic!("the turn that was stopped is over");
    };
    assert_eq!((status.as_str(), text.as_str()), ("interrupted", ""));
}

/// Sends a message somebody else than the user wrote.
fn send_from(world: &mut World, actor: &mut Actor, origin: Origin, id: &str, text: &str) {
    let now = world.tick();
    let sent = Message {
        origin,
        ..message(id, text)
    };
    let (_, out) = actor.send(&sent, Admission::Queue, now).unwrap();
    world.carry_out(actor, out);
}

#[test]
fn what_an_agent_last_finished_for_its_user_is_the_end_of_the_turn_their_newest_message_began() {
    let mut world = World::new("finished");
    let mut actor = world.open();
    let theirs = |origin: &str| matches!(origin, "user" | "oracle");
    // What it last finished for them: the message, what was answered, and when.
    let finished_since = |actor: &Actor, since: i64| {
        let found = actor.last_finished_for(theirs, since).unwrap();
        found.map(|(asked, answer)| {
            let Entry::Reply(reply) = &answer.entry else {
                panic!("what closed the turn is no answer: {answer:?}");
            };
            let ended = answer.turn.as_ref().unwrap().ended_at_ms;
            (asked.entry.id().to_string(), reply.text.clone(), ended)
        })
    };
    let finished = |actor: &Actor| finished_since(actor, 0);
    let ended = |actor: &Actor, id: &str| actor.end_of(id).unwrap().unwrap().ended_at_ms;
    let answers = |world: &mut World, actor: &mut Actor, turn: u64, said: &str| {
        world.says(turn, said);
        world.exits(turn, Some(0), None);
        world.hint(actor);
    };
    let the = |id: &str, said: &str, ended: i64| Some((id.to_string(), said.to_string(), ended));
    let an_agent = || Origin::Agent {
        agent_id: "a2".to_string(),
    };

    // An agent nobody wrote to finished nothing, and neither has one that is answering.
    assert_eq!(finished(&actor), None);
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    assert_eq!(finished(&actor), None);
    // Its answer is what it finished: until it is too long ago for whoever asks.
    answers(&mut world, &mut actor, 1, "the first answer");
    let first = ended(&actor, "u-1");
    assert_eq!(finished(&actor), the("u-1", "the first answer", first));
    assert_eq!(
        finished_since(&actor, first),
        the("u-1", "the first answer", first)
    );
    assert_eq!(finished_since(&actor, first + 1), None);

    // What another agent writes to it changes nothing: while that is answered, while more
    // of it waits, and after.
    send_from(&mut world, &mut actor, an_agent(), "u-2", "from an agent");
    assert_eq!(finished(&actor), the("u-1", "the first answer", first));
    send_from(&mut world, &mut actor, an_agent(), "u-2b", "and more");
    assert_eq!(actor.queue().unwrap().len(), 1);
    assert_eq!(finished(&actor), the("u-1", "the first answer", first));
    // What the user leaves for later is what he wrote since, though it waits its turn; and
    // no longer once he took it back.
    world.send(&mut actor, "u-3", "and then?", Admission::Later);
    assert_eq!(finished(&actor), None);
    let now = world.tick();
    let (was_waiting, out) = actor.withdraw(TurnId(4), "peter", now).unwrap();
    assert!(was_waiting);
    world.carry_out(&mut actor, out);
    assert_eq!(finished(&actor), the("u-1", "the first answer", first));
    answers(&mut world, &mut actor, 2, "for the agent");
    answers(&mut world, &mut actor, 3, "and for the agent again");
    assert_eq!(finished(&actor), the("u-1", "the first answer", first));

    // What the Oracle hands it for the user is the user's own: nothing while it is
    // answered, and then its answer.
    let oracle = Origin::Trigger {
        name: "oracle".to_string(),
    };
    send_from(&mut world, &mut actor, oracle, "u-4", "look into it");
    assert_eq!(finished(&actor), None);
    answers(&mut world, &mut actor, 5, "found");
    let fourth = ended(&actor, "u-4");
    assert_eq!(finished(&actor), the("u-4", "found", fourth));

    // A turn of the user's that failed finished nothing, whatever it said before; and what
    // was finished before it is what he went on from.
    world.send(&mut actor, "u-5", "go on", Admission::Queue);
    world.says(6, r#"{"reply": "half an answer"}"#);
    world.says(6, r#"{"fail": "it broke"}"#);
    world.exits(6, Some(1), None);
    world.hint(&mut actor);
    assert_eq!(actor.end_of("u-5").unwrap().unwrap().status, "failed");
    assert_eq!(finished(&actor), None);
    // Nor did one that was stopped, though what it had said by then is what closed it.
    world.send(&mut actor, "u-5b", "go on then", Admission::Queue);
    world.says(7, r#"{"reply": "as far as I got"}"#);
    world.hint(&mut actor);
    let now = world.tick();
    let (_, out) = actor.stop("peter", now).unwrap();
    world.carry_out(&mut actor, out);
    world.exits(7, None, Some(15));
    world.hint(&mut actor);
    let stopped = actor.end_of("u-5b").unwrap().unwrap();
    assert_eq!(stopped.status, "interrupted");
    assert_ne!(stopped.closes, "u-5b");
    assert_eq!(finished(&actor), None);
    let now = world.tick();
    let (_, out) = actor.resume("peter", now).unwrap();
    world.carry_out(&mut actor, out);
    // Nor did one that ran to its end and said nothing.
    world.send(&mut actor, "u-6", "say nothing", Admission::Queue);
    answers(&mut world, &mut actor, 8, r#"{"activity": "thinking"}"#);
    assert_eq!(actor.end_of("u-6").unwrap().unwrap().status, "completed");
    assert_eq!(finished(&actor), None);

    // It is read from the log: the same after the Host was started again.
    world.send(&mut actor, "u-7", "and now?", Admission::Queue);
    answers(&mut world, &mut actor, 9, "the last answer");
    let seventh = ended(&actor, "u-7");
    assert_eq!(finished(&actor), the("u-7", "the last answer", seventh));
    drop(actor);
    let mut actor = world.open();
    assert_eq!(finished(&actor), the("u-7", "the last answer", seventh));

    // An agent that is started again has finished nothing in the conversation that begins:
    // not when another agent writes to it, and then what it answers the user there.
    let now = world.tick();
    let (started, out) = actor.start_again(now).unwrap();
    assert!(started);
    world.carry_out(&mut actor, out);
    assert_eq!(finished(&actor), None);
    send_from(
        &mut world,
        &mut actor,
        an_agent(),
        "u-8",
        "from an agent again",
    );
    answers(&mut world, &mut actor, 10, "for the agent again");
    assert_eq!(finished(&actor), None);
    world.send(&mut actor, "u-9", "anew", Admission::Queue);
    answers(
        &mut world,
        &mut actor,
        11,
        "the first answer of the new one",
    );
    let ninth = ended(&actor, "u-9");
    assert_eq!(
        finished(&actor),
        the("u-9", "the first answer of the new one", ninth)
    );
}

#[test]
fn provider_visits_commit_one_cursor_with_job_records_and_refuse_replayed_reads() {
    use clarp_kernel::jobs::JobStatus;
    use clarp_kernel::provider_tasks::{self as rules, Attempt, Cursor, FinalRead, Visit};
    let mut world = World::new("native-task");
    use clarp_ports::log::{AgentLog, Item, Kinds, LogError, NewItem, Seq};
    struct FailFirstNativeWrite(Box<dyn AgentLog>, bool);
    impl AgentLog for FailFirstNativeWrite {
        fn append(&mut self, items: &[NewItem]) -> Result<Seq, LogError> {
            if self.1 && items.iter().any(|i| i.kind == kind::PROVIDER_JOBS) {
                self.1 = false;
                return Err(LogError::Storage("fixture refused this append".into()));
            }
            self.0.append(items)
        }
        fn last_seq(&self) -> Result<Seq, LogError> {
            self.0.last_seq()
        }
        fn read_after(&self, n: Seq, k: Kinds, l: usize) -> Result<Vec<Item>, LogError> {
            self.0.read_after(n, k, l)
        }
        fn read_before(&self, n: Seq, k: Kinds, l: usize) -> Result<Vec<Item>, LogError> {
            self.0.read_before(n, k, l)
        }
        fn find(&self, key: &str) -> Result<Option<Item>, LogError> {
            self.0.find(key)
        }
    }
    let log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let (mut actor, _) = Actor::open(
        world.profile.clone(),
        world.backend.clone(),
        Box::new(FailFirstNativeWrite(log, true)),
        world.now_ms,
    )
    .unwrap();
    let id = rules::job_id(&world.profile.agent_id, "fixture", "tool");
    let owner = Attempt {
        turn: 1,
        attempt: 2,
    };
    let mut visit=Visit{native:"fixture".into(),bound_at:90,owner:Some(owner),expected:0,cursor:Cursor{device:1,inode:2,offset:256,..Default::default()},
        final_read:None,actions:vec![serde_json::from_value(json!({"tool":"tool","at":100,"state":"launching","title":"Read","project":"fixture"})).unwrap(),
        serde_json::from_value(json!({"tool":"tool","at":101,"state":"running","task":"child"})).unwrap()],eof:true};
    let revision = std::cell::Cell::new(500);
    let next = || {
        revision.set(revision.get() + 1);
        revision.get()
    };
    // When the one append fails, neither the advancing cursor nor any
    // public job or timeline entry escapes. The same batch can be retried.
    assert!(
        actor
            .apply_provider_visit(visit.clone(), 101, next)
            .is_err()
    );
    assert!(actor.jobs().get(&id).is_none());
    assert!(actor.provider_session("fixture").is_none());
    assert!(actor.job_timeline(&id, 10).unwrap().is_empty());
    actor
        .apply_provider_visit(visit.clone(), 101, next)
        .unwrap();
    assert_eq!(actor.jobs().get(&id).unwrap().status, JobStatus::Running);
    assert_eq!(actor.job_timeline(&id, 10).unwrap().len(), 2);
    // A stale read cannot advance the file position or retire this attempt.
    visit.final_read = Some(FinalRead {
        attempt: Some(owner),
        successor: None,
        exited_at: 200,
        device: 1,
        inode: 2,
        end: 900,
    });
    visit.cursor.offset = 500;
    visit.actions.clear();
    visit.eof = false;
    actor
        .apply_provider_visit(visit.clone(), 200, next)
        .unwrap();
    assert_eq!(
        actor.provider_session("fixture").unwrap().cursor.offset,
        256
    );
    visit.expected = 1;
    actor
        .apply_provider_visit(visit.clone(), 200, next)
        .unwrap();
    drop(actor);
    let mut actor = world.open();
    let saved = actor.provider_session("fixture").unwrap();
    assert_eq!(saved.final_read, visit.final_read);
    assert_eq!(saved.links[&id].attempt, owner);
    assert_eq!(actor.jobs().get(&id).unwrap().heartbeat_at_ms, None);
    visit.expected = saved.revision;
    visit.cursor.offset = 900;
    visit.eof = true;
    actor
        .apply_provider_visit(visit.clone(), 202, next)
        .unwrap();
    assert_eq!(actor.jobs().get(&id).unwrap().outcome_state(), "unknown");
    assert_eq!(
        actor.jobs().get(&id).unwrap().metadata["stop_basis"],
        "turn_exit"
    );
    assert_eq!(
        actor.jobs().get(&id).unwrap().metadata["turn_exited_at"],
        200
    );
    let mut actor = world.open();
    let saved = actor.provider_session("fixture").unwrap();
    assert_eq!(saved.final_read, None);
    visit.expected = saved.revision;
    visit.owner = None;
    visit.final_read = None;
    visit.cursor.offset += 100;
    visit.actions.push(serde_json::from_value(json!({"tool":"tool","at":180,"state":"completed","task":"child","require_receipt":true})).unwrap());
    actor.apply_provider_visit(visit, 205, next).unwrap();
    assert_eq!(actor.jobs().get(&id).unwrap().status, JobStatus::Succeeded);
    assert_eq!(actor.job_timeline(&id, 10).unwrap().len(), 4);
    let log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let entries = log
        .read_after(0, clarp_ports::log::Kinds::only(kind::PROVIDER_JOBS), 10)
        .unwrap();
    assert_eq!(entries.len(), 4);
    for item in entries {
        let kept: serde_json::Value = serde_json::from_slice(&item.body).unwrap();
        assert!(kept.get("actions").is_none());
        assert!(kept["session"]["cursor"].is_object() && kept["records"].is_array());
    }
    // The final byte boundary is durable while more than 64 tasks await
    // reconciliation. The successor cannot inherit any of those tasks.
    let archive = "crowded";
    let successor = Attempt {
        turn: 2,
        attempt: 1,
    };
    actor
        .provider_boundary(archive, Some(owner), (0, 0, 0), 300)
        .unwrap();
    let drain = |actor: &mut Actor, at| {
        let mut v = actor
            .provider_session(archive)
            .unwrap()
            .visit(archive.into());
        v.eof = true;
        actor.apply_provider_visit(v, at, next).unwrap();
    };
    drain(&mut actor, 300);
    for group in [0..64, 64..65] {
        let mut v = actor
            .provider_session(archive)
            .unwrap()
            .visit(archive.into());
        for n in group {
            v.actions.push(serde_json::from_value(json!({"tool":format!("tool-{n}"),"state":"launching","at":301,"title":"Fixture"})).unwrap());
        }
        v.cursor.offset += 1;
        v.cursor.device = 1;
        v.cursor.inode = 3;
        v.eof = true;
        actor.apply_provider_visit(v, 301, next).unwrap();
    }
    actor
        .provider_boundary(archive, Some(successor), (1, 3, 2), 400)
        .unwrap();
    drain(&mut actor, 400);
    assert_eq!(
        actor
            .jobs()
            .active()
            .filter(|j| j.metadata["native_session_id"] == archive)
            .count(),
        1
    );
    drop(actor);
    let mut actor = world.open();
    assert_eq!(actor.provider_session(archive).unwrap().owner, Some(owner));
    // Even a long outage cannot let the independent retention sweep
    // forget the one launch link whose final write is still outstanding.
    assert!(
        !actor
            .expire_provider_links(archive, 401 + 7 * 86_400_000)
            .unwrap()
    );
    drain(&mut actor, 401);
    assert_eq!(
        actor.provider_session(archive).unwrap().owner,
        Some(successor)
    );
    assert!(
        actor
            .provider_session(archive)
            .unwrap()
            .final_read
            .is_none()
    );
    assert_eq!(
        actor
            .jobs()
            .active()
            .filter(|j| j.metadata["native_session_id"] == archive)
            .count(),
        0
    );
    // The original exit time survives recovery. Its links are still
    // actionable at the retention boundary and removed one millisecond later.
    let week = 7 * 86_400_000;
    assert!(!actor.expire_provider_links(archive, 400 + week).unwrap());
    assert_eq!(actor.provider_session(archive).unwrap().links.len(), 65);
    assert!(actor.expire_provider_links(archive, 401 + week).unwrap());
    assert!(actor.provider_session(archive).unwrap().links.is_empty());
    // Equal native identities are displayed under the earliest registration,
    // including when an older ordinary job acquires its link later.
    let provenance =
        json!({"provider":"claude","native_session_id":"fixture","tool_use_id":"tool"});
    let register = |actor: &mut Actor, name: &str, metadata: serde_json::Value| {
        let command = clarp_kernel::jobs::JobCommand::Register {
            id: name.into(),
            kind: "fixture".into(),
            title: "Explicit".into(),
            queued: false,
            detail: String::new(),
            worker: clarp_kernel::jobs::Worker::none(),
            restart_cancelled: false,
            started_trace_id: String::new(),
            heartbeat_timeout_ms: None,
            metadata,
        };
        let (receipt, _) = actor.job(command, 500, next).unwrap();
        receipt.unwrap();
    };
    let replacement = |actor: &Actor| {
        actor
            .jobs()
            .provider_replacement(actor.jobs().get(&id).unwrap())
            .map(str::to_owned)
    };
    register(&mut actor, "z-first", json!({}));
    register(&mut actor, "a-second", provenance.clone());
    assert_eq!(replacement(&actor).as_deref(), Some("a-second"));
    register(&mut actor, "z-first", provenance.clone());
    assert_eq!(replacement(&actor).as_deref(), Some("z-first"));
    let mut actor = world.open();
    assert_eq!(replacement(&actor).as_deref(), Some("z-first"));
    let last = actor.job_timeline(&id, 1).unwrap();
    assert_eq!(
        last[0].note,
        "Display projection changed; native task lifecycle unchanged"
    );
    assert_eq!(
        last[0].job.revision,
        actor.jobs().get(&id).unwrap().revision
    );
    register(&mut actor, "z-first", json!({}));
    assert_eq!(replacement(&actor).as_deref(), Some("a-second"));
    register(&mut actor, "a-second", json!({}));
    assert_eq!(replacement(&actor), None);
}

#[test]
fn incoming_goal_events_keep_disjoint_ids_and_reject_a_collision_atomically() {
    use clarp_actor::Kept;
    use clarp_kernel::goals::{GoalBook, Owner, ledger::Event};
    let mut w = World::new("ledger-import");
    use clarp_ports::log::{AgentLog, Item, Kinds, LogError, NewItem, Seq};
    use std::sync::atomic::AtomicBool;
    struct Cut {
        inner: Box<dyn AgentLog>,
        fail: Arc<AtomicBool>,
    }
    impl AgentLog for Cut {
        fn append(&mut self, items: &[NewItem]) -> Result<Seq, LogError> {
            if self.fail.swap(false, Ordering::SeqCst) {
                return Err(LogError::Storage("cut before append".into()));
            }
            self.inner.append(items)
        }
        fn last_seq(&self) -> Result<Seq, LogError> {
            self.inner.last_seq()
        }
        fn find(&self, key: &str) -> Result<Option<Item>, LogError> {
            self.inner.find(key)
        }
        fn read_before(&self, b: Seq, k: Kinds, n: usize) -> Result<Vec<Item>, LogError> {
            self.inner.read_before(b, k, n)
        }
        fn read_after(&self, a: Seq, k: Kinds, n: usize) -> Result<Vec<Item>, LogError> {
            self.inner.read_after(a, k, n)
        }
    }
    let fail = Arc::new(AtomicBool::new(false));
    let log = Cut {
        inner: w
            .engine
            .open(&w.profile.dir, standard_set("zstd").unwrap())
            .unwrap(),
        fail: fail.clone(),
    };
    let (mut actor, _) = Actor::open(
        w.profile.clone(),
        w.backend.clone(),
        Box::new(log),
        w.now_ms,
    )
    .unwrap();
    let make = |name: &str| {
        let row = json!({"plan_id":name,"agent_id":"a1","status":"active","goal":{"history":[]}});
        GoalBook::new()
            .taken_over(
                Owner {
                    agent_id: "a1",
                    session: "fixture",
                },
                &row,
                &[],
            )
            .unwrap()
    };
    let event = |id: i64, name: &str| {
        serde_json::from_value::<Event>(json!({
        "event_id":id,"plan_id":name,"at":100,"kind":"checkpoint","subject":"goal","actor_kind":"owner","actor_agent_id":"a1","delegation_id":"","basis":"","source_refs":["goal_event:3"],"reason":"","prior":null,"new":{},"plan_revision":0
    })).unwrap()
    };
    let first = make("a1:first");
    let old = vec![event(3, "a1:first"), event(40, "a1:first")];
    fail.store(true, Ordering::SeqCst);
    let refused = actor.keep(
        &Kept {
            goal: Some(&first),
            imported_events: Some(&old),
            applied_cursor: Some(("apply", 100)),
            ..Default::default()
        },
        199,
    );
    assert!(refused.is_err());
    assert_eq!(actor.next_goal_event_id().unwrap(), 1);
    assert!(actor.goals().plan("a1:first").is_none());
    let disk = w
        .engine
        .open(&w.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    for key in [
        "ledger/id/3",
        "ledger/id/40",
        "ledger/tail/a1:first",
        "ledger/applied/apply",
        "g-a1:first",
    ] {
        assert!(disk.find(key).unwrap().is_none());
    }
    actor
        .keep(
            &Kept {
                goal: Some(&first),
                imported_events: Some(&old),
                applied_cursor: Some(("apply", 100)),
                ..Default::default()
            },
            200,
        )
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<i64>(&disk.find("ledger/applied/apply").unwrap().unwrap().body)
            .unwrap(),
        40
    );
    assert_eq!(actor.next_goal_event_id().unwrap(), 41);
    // A failed explicit subgoal edit cannot consume an event ID, change its
    // summary, or appear in either the log or the book.
    let (proposed, subgoal_event) = actor
        .goals()
        .owner_subgoal(
            "a1:first",
            "add",
            &json!({"subgoal_id":"child","title":"Child"}),
            None,
            201,
        )
        .unwrap();
    let before = actor.goals().get("a1:first", 201).unwrap();
    let seq = disk.last_seq().unwrap();
    fail.store(true, Ordering::SeqCst);
    assert!(
        actor
            .keep(
                &Kept {
                    goal: Some(&proposed),
                    subgoal_event: Some(&subgoal_event),
                    ..Default::default()
                },
                201
            )
            .is_err()
    );
    assert_eq!(disk.last_seq().unwrap(), seq);
    assert_eq!(actor.goals().get("a1:first", 201).unwrap(), before);
    assert_eq!(actor.next_goal_event_id().unwrap(), 41);
    let second = make("a1:second");
    let mut enters = vec![event(7, "a1:second"), event(40, "a1:second")];
    let open_log = || {
        w.engine
            .open(&w.profile.dir, standard_set("zstd").unwrap())
            .unwrap()
    };
    let last = open_log().last_seq().unwrap();
    let err = actor
        .keep(
            &Kept {
                goal: Some(&second),
                imported_events: Some(&enters),
                entry_source: Some("source"),
                ..Default::default()
            },
            300,
        )
        .unwrap_err();
    assert!(err.to_string().contains("already belongs"));
    assert_eq!(open_log().last_seq().unwrap(), last);
    assert!(actor.goals().plan("a1:second").is_none());
    assert!(open_log().find("ledger/id/7").unwrap().is_none());
    enters[1].event_id = 19;
    actor
        .keep(
            &Kept {
                goal: Some(&second),
                imported_events: Some(&enters),
                entry_source: Some("source"),
                ..Default::default()
            },
            400,
        )
        .unwrap();
    assert_eq!(actor.next_goal_event_id().unwrap(), 42);
    let summary = actor.goals().get("a1:second", 400).unwrap();
    assert_eq!(summary["ledger"]["event_count"], 3);
    assert_eq!(summary["ledger"]["last_event_at"], 400);
    let empty = make("a1:empty");
    actor
        .keep(
            &Kept {
                goal: Some(&empty),
                imported_events: Some(&[]),
                ..Default::default()
            },
            450,
        )
        .unwrap();
    let row = |key: &str| {
        serde_json::from_slice::<serde_json::Value>(&open_log().find(key).unwrap().unwrap().body)
            .unwrap()
    };
    assert_eq!(row("ledger/id/41"), json!(["a1:second", 3]));
    assert_eq!(row("ledger/event/a1:second/2"), json!(enters[1]));
    let latest = row("ledger/event/a1:second/3");
    assert_eq!(latest["event_id"], 41);
    assert_eq!(latest["kind"], "plan_imported");
    assert_eq!(
        latest["new"],
        json!({"from":"source","plan_id":"a1:second","first_id":7,"last_id":19})
    );
    let (after, more) = actor.goal_events("a1:second", 40, 20).unwrap();
    assert_eq!(after.len(), 1);
    assert!(!more);
    assert_eq!(json!(after[0]), latest);
    drop(actor);
    let actor = w.open();
    assert!(actor.goal_events("a1:empty", 0, 20).unwrap().0.is_empty());
    assert_eq!(actor.next_goal_event_id().unwrap(), 42);
}

#[test]
fn a_legacy_goal_gets_only_its_surviving_history_and_one_status_baseline() {
    use clarp_kernel::goals::{GoalBook, Owner};
    use clarp_ports::log::NewItem;
    let mut w = World::new("legacy-ledger");
    let book = GoalBook::new();
    let plan = json!({"agent_id":"a1","plan_id":"a1:legacy","status":"paused","revision":7,"updated_at":90,
        "ledger":{"event_count":301,"last_event_at":82},"goal":{"history_offset":300,"history":[
            {"kind":"step","at":82,"revision":7,"detail":{"item_id":"s","reason":"ready"}}]}});
    let change = book
        .taken_over(
            Owner {
                agent_id: "a1",
                session: "fixture",
            },
            &plan,
            &[],
        )
        .unwrap();
    let mut log = w
        .engine
        .open(&w.profile.dir, standard_set("none").unwrap())
        .unwrap();
    let stored = serde_json::to_vec(&book.record(&change, 90)).unwrap();
    log.append(&[NewItem::new(kind::GOAL, 90, stored).keyed("g-a1:legacy")])
        .unwrap();
    for _ in 0..2 {
        let actor = w.open();
        let (events, more) = actor.goal_events("a1:legacy", 0, 500).unwrap();
        assert!(!more);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].actor_kind, "legacy");
        assert_eq!(events[0].subject, "step:s");
        assert_eq!(
            events[0].new,
            json!({"detail":{"item_id":"s","reason":"ready"}})
        );
        assert_eq!(events[1].kind, "ledger_started");
        assert_eq!(events[1].new, json!({"status":"paused"}));
        assert_eq!(actor.next_goal_event_id().unwrap(), 3);
        let plan = actor.goals().get("a1:legacy", 100).unwrap();
        assert_eq!(plan["ledger"]["event_count"], 2);
        assert_eq!(plan["ledger"]["last_event_at"], 90);
        assert_eq!(plan["goal"]["history_offset"], 300);
    }
}

#[test]
fn the_principals_mailbox_orders_delegation_changes_and_preserves_them_on_reopen() {
    use clarp_actor::delegation::{Binding, Transition};
    let mut world = World::new("delegation-authority");
    let binding = Binding {
        delegation_id: "dg-a".into(),
        delegate_agent_id: "helper".into(),
    };
    let start = Transition::Start {
        binding: binding.clone(),
    };
    let stop = Transition::Stop {
        binding: binding.clone(),
        reason: "finished".into(),
    };
    let mut actor = world.open();
    assert!(!actor.admits_delegate("dg-a", Some("helper")));
    assert!(actor.change_delegation(start.clone(), 100).unwrap());
    assert!(actor.change_delegation(start.clone(), 101).unwrap());
    assert!(actor.admits_delegate("dg-a", Some("helper")));
    assert!(!actor.admits_delegate("dg-other", Some("helper")));
    assert!(!actor.admits_delegate("dg-a", None));
    assert!(!actor.admits_delegate("dg-a", Some("stranger")));
    let receipt = |actor: &mut Actor| {
        actor.keep(
            &clarp_actor::Kept {
                applied_cursor: Some(("dg-a", 0)),
                ..Default::default()
            },
            101,
        )
    };
    assert!(
        actor
            .as_delegate("dg-a", Some("helper"), receipt)
            .unwrap()
            .is_some()
    );
    drop(actor);
    let mut actor = world.open();
    assert_eq!(actor.active_delegation(), Some(&binding));
    assert!(actor.change_delegation(stop.clone(), 102).unwrap());
    assert!(!actor.admits_delegate("dg-a", Some("helper")));
    drop(actor);
    let mut actor = world.open();
    let port = world
        .engine
        .open(&world.profile.dir, standard_set("none").unwrap())
        .unwrap();
    let before = port.last_seq().unwrap();
    assert!(
        actor
            .as_delegate("dg-a", Some("helper"), receipt)
            .unwrap()
            .is_none()
    );
    assert_eq!(port.last_seq().unwrap(), before);
    assert_eq!(actor.active_delegation(), None);
    assert_eq!(
        actor.delegation_transition("dg-a").unwrap(),
        Some(stop.clone())
    );
    assert!(actor.change_delegation(stop, 103).unwrap());
    assert!(!actor.change_delegation(start, 104).unwrap());
}

#[test]
fn the_delegates_baseline_is_the_revision_at_the_requested_message_offset() {
    let mut world = World::new("delegate-baseline");
    let mut actor = world.open();
    assert_eq!(actor.delegation_baseline(0).unwrap(), 0);
    let input = (0..301)
        .map(|n| {
            let id = format!("row-{n}");
            ImportedRow {
                id: id.clone(),
                ts_ms: n,
                row: json!({"id":id,"role":"user","text":"fixture"}),
            }
        })
        .collect();
    let (taken, _) = actor.import("source", None, input, 1000).unwrap();
    assert_eq!(taken, Ok(301));
    let rows = actor.tail_of_any(400, Which::All).unwrap().entries;
    assert_eq!(rows.len(), 301);
    for offset in [0, 1, 199, 200, 255, 256, 300] {
        assert_eq!(
            actor.delegation_baseline(offset).unwrap(),
            rows[300 - offset].revision as i64
        );
    }
    assert_eq!(actor.delegation_baseline(301).unwrap(), 0);
}

/// A log that counts every item it hands out: what reading the delivery of sends costs.
struct Counted {
    inner: Box<dyn clarp_ports::log::AgentLog>,
    read: Arc<AtomicU64>,
}

impl clarp_ports::log::AgentLog for Counted {
    fn append(
        &mut self,
        items: &[clarp_ports::log::NewItem],
    ) -> Result<u64, clarp_ports::log::LogError> {
        self.inner.append(items)
    }
    fn last_seq(&self) -> Result<u64, clarp_ports::log::LogError> {
        self.inner.last_seq()
    }
    fn read_after(
        &self,
        after: u64,
        kinds: clarp_ports::log::Kinds,
        limit: usize,
    ) -> Result<Vec<clarp_ports::log::Item>, clarp_ports::log::LogError> {
        let items = self.inner.read_after(after, kinds, limit)?;
        self.read
            .fetch_add(items.len() as u64 + 1, Ordering::SeqCst);
        Ok(items)
    }
    fn read_before(
        &self,
        before: u64,
        kinds: clarp_ports::log::Kinds,
        limit: usize,
    ) -> Result<Vec<clarp_ports::log::Item>, clarp_ports::log::LogError> {
        let items = self.inner.read_before(before, kinds, limit)?;
        self.read
            .fetch_add(items.len() as u64 + 1, Ordering::SeqCst);
        Ok(items)
    }
    fn find(
        &self,
        key: &str,
    ) -> Result<Option<clarp_ports::log::Item>, clarp_ports::log::LogError> {
        self.read.fetch_add(1, Ordering::SeqCst);
        self.inner.find(key)
    }
}

/// An agent of ten thousand turns: what a page of the feed, a bootstrap of it and a page's
/// rows are given of their sends' delivery is read from what the actor holds, and nothing of the
/// log; and what it holds after a restart is the send that can still change, not the history.
#[test]
fn the_delivery_of_ten_thousand_turns_is_read_without_reading_the_log() {
    use clarp_kernel::agent::Command;
    use clarp_kernel::delivery::{Query, Scope};
    use clarp_kernel::journal::{Incoming, Recorder};
    use clarp_kernel::turn::RunOutcome;

    let mut world = World::new("deliveries");
    let log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let mut recorder = Recorder::open(log).unwrap();
    let message = |n: u64| {
        let said = Message {
            id: format!("u-m{n}"),
            text: format!("message {n}"),
            origin: Origin::User,
            trace_id: Some(format!("t{n}")),
            ..Message::default()
        };
        Incoming {
            key: Some(said.id.clone()),
            body: serde_json::to_vec(&said).unwrap(),
            origin: Origin::User,
            admission: Admission::Queue,
            coordination: None,
            user_word: false,
        }
    };
    let ended = |recorder: &mut Recorder, turn: TurnId, now: i64| {
        let outcome = RunOutcome::Completed;
        recorder
            .handle(Command::TurnEnded { turn, outcome }, now)
            .unwrap();
    };
    for n in 1..=10_000 {
        let now = world.tick();
        let turn = recorder
            .accept_message(message(n), now)
            .unwrap()
            .turn
            .unwrap();
        ended(&mut recorder, turn, world.tick());
    }
    // One more runs, the next waits behind it, and the user stops the agent: the one that
    // waits is held.
    let running = recorder
        .accept_message(message(10_001), world.tick())
        .unwrap();
    let turn = running.turn.unwrap();
    recorder
        .handle(Command::TurnStarted { turn }, world.tick())
        .unwrap();
    recorder
        .accept_message(message(10_002), world.tick())
        .unwrap();
    let stop = Command::Stop {
        by: clarp_kernel::control::Control::by("user"),
    };
    recorder.handle(stop, world.tick()).unwrap();
    let stopped = RunOutcome::Stopped {
        by: "user".to_string(),
    };
    recorder
        .handle(
            Command::TurnEnded {
                turn,
                outcome: stopped,
            },
            world.tick(),
        )
        .unwrap();
    // How the held send stands before the Host goes: fenced by the user's Stop.
    let before = recorder
        .agent()
        .deliveries()
        .sends()
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(before.len(), 1, "{before:?}");
    let held = before[0].clone();
    drop(recorder);

    let read = Arc::new(AtomicU64::new(0));
    let log = Counted {
        inner: world
            .engine
            .open(&world.profile.dir, standard_set("zstd").unwrap())
            .unwrap(),
        read: read.clone(),
    };
    let now = world.tick();
    let (mut actor, _) = Actor::open(
        world.profile.clone(),
        world.backend.clone(),
        Box::new(log),
        now,
    )
    .unwrap();
    let scope = Scope {
        server_id: "host".into(),
        agent_id: "a1".into(),
        release: "in-process".into(),
        instance: "i".into(),
    };
    let row =
        |n: u64| json!({"role": "user", "id": format!("u-m{n}"), "trace_id": format!("t{n}")});
    read.store(0, Ordering::SeqCst);
    // What changed before the Host started is not told again, and the send whose turn is not
    // over is held as it was.
    assert!(actor.take_deliveries(world.tick()).unwrap().is_empty());
    assert_eq!(actor.held_deliveries(), 1);
    // A page's rows: an old send shows nothing; the held one is shown as it was before:
    // stopped.
    let mut rows = vec![row(5), row(10_002)];
    let top = actor.delivery(&mut rows, &Query::default(), &scope);
    assert!(rows[0].get("delivery").is_none(), "{rows:?}");
    let shown = &rows[1]["delivery"];
    assert_eq!(
        (&shown["state"], &shown["rev"], &shown["seq"]),
        (&json!("stopped"), &json!(held.rev), &json!(held.seq)),
        "{rows:?}"
    );
    assert_eq!(top["delivery_stop_generation"], 1);
    // A bootstrap of the feed, and a page of it from its start, of the generation it has.
    let bootstrap = Query {
        since: Some(0),
        ..Query::default()
    };
    let first = actor.delivery(&mut Vec::new(), &bootstrap, &scope);
    let updates = first["delivery_updates"].as_array().unwrap();
    assert_eq!(updates.len(), 1, "{first:?}");
    assert_eq!(updates[0]["message_id"], "u-m10002");
    let page = Query {
        since: Some(0),
        generation: Some(1),
        carried: ("in-process".into(), "i".into()),
        ..Query::default()
    };
    let paged = actor.delivery(&mut Vec::new(), &page, &scope);
    assert_eq!(paged["delivery_cursor_expired"], false, "{paged:?}");
    assert_eq!(read.load(Ordering::SeqCst), 0, "nothing of the log is read");
    // The resume runs the held one: its launch is told, as before the restart.
    actor.resume("user", world.tick()).unwrap();
    read.store(0, Ordering::SeqCst);
    assert_eq!(actor.take_deliveries(world.tick()).unwrap(), ["u-m10002"]);
    // A send the actor knows is not read again when it changes.
    assert_eq!(
        read.load(Ordering::SeqCst),
        0,
        "a known send's names are not read again"
    );
    // One more behind it: admitted and pending, its names read once (one call, one item), and
    // nothing to tell yet.
    let behind = Message {
        id: "u-m10003".into(),
        text: "message 10003".into(),
        origin: Origin::User,
        trace_id: Some("t10003".into()),
        ..Message::default()
    };
    actor.send(&behind, Admission::Queue, world.tick()).unwrap();
    read.store(0, Ordering::SeqCst);
    assert!(actor.take_deliveries(world.tick()).unwrap().is_empty());
    assert_eq!(
        read.load(Ordering::SeqCst),
        2,
        "a send's names are read once"
    );
    assert_eq!(actor.held_deliveries(), 2);
}

// ---- following a conversation by revision ---------------------------------------------------

/// A client that follows a conversation by revision holds, after every change of it, the rows
/// a client that reads it anew reads. What the two hold is compared after every step: one
/// scripted case for each way a conversation changes, and walks over the same moves.
mod follow_by_revision {
    use std::collections::{BTreeMap, HashMap, HashSet};

    use clarp_actor::conversation::{Page, Versioned};
    use clarp_actor::helper_cells::HelperRows;
    use clarp_backend::{Interpreter, Launch, TurnSpec};
    use clarp_kernel::conversation::{ToolCall, ToolStatus, TurnEnd};

    use super::*;

    /// A tool that lets go of the conversations it names `gone-…`, as Antigravity prunes old
    /// ones: a turn that would continue one begins a new conversation, and when the tool names
    /// that one the Host carries the agent's conversation over.
    struct LetsGo(Scripted);

    impl Backend for LetsGo {
        fn id(&self) -> &'static str {
            self.0.id()
        }

        fn launch(&self, spec: &TurnSpec) -> Launch {
            self.0.launch(spec)
        }

        fn interpreter(&self, turn: u64, name: &str) -> Box<dyn Interpreter> {
            self.0.interpreter(turn, name)
        }

        fn keeps(&self, session: &str) -> bool {
            !session.starts_with("gone-")
        }
    }

    /// What a client shows of a row: the row itself, the uses of the tools its message calls
    /// as they stand, how its turn ended when it is the row that closed it, whether it was said
    /// along the way, and whether it is still being written. Its revision is how a client
    /// knows that it changed; its time is compared by itself ([`TIME`]).
    ///
    /// The names and sessions of the other agents a row names (`sender_name`,
    /// `sender_session`, `reply_to_name`, `reply_to_session`) are the roster's when the row is
    /// read: the door fills them in (`clarp-host` `wire::roster_names`, held to the Python
    /// Host by its vectors and Host test), and they change without the row's revision moving.
    /// So they are compared only while the roster has not changed since the row was given:
    /// here, where there is no roster, a row's sender is the agent's id and what was kept when
    /// its message was taken, which never changes.
    type Shows = (Entry, Vec<ToolCall>, Option<TurnEnd>, bool, bool);

    fn shows(row: &Versioned) -> Shows {
        (
            row.entry.clone(),
            row.tools.clone(),
            row.turn.clone(),
            row.commentary,
            row.live,
        )
    }

    const SAME_REVISION: &str =
        "a row the follower holds otherwise than a reload reads it, at the revision it holds";
    const NOT_GIVEN: &str = "a row that changed to a higher revision and was not given again";
    const MISSING: &str = "a row a reload reads that the follower was never given";
    const GONE: &str = "a row the follower holds that a reload does not read";
    const LOWER: &str = "a row given at a lower revision than the one the follower holds";
    const AT_OR_BELOW: &str = "a change given at or below the cursor it was asked after";
    const NOT_ASCENDING: &str = "a page of changes that is not ascending by revision";
    const BACK: &str = "a cursor that goes back";
    const TIME: &str = "a row the follower holds at another time than a reload reads it";
    const ORDER: &str = "a conversation read anew in pages in another order than in one";
    const STUCK: &str = "an older page that gives nothing new while it says there is more";
    const ABOVE_CURSOR: &str = "a row of a page of changes newer than the page's cursor";
    const TWICE: &str = "a row given twice in one pass";
    const EMPTY: &str = "a page of changes with no row that says there is more";

    /// What was found: for each kind, how often, and where first.
    #[derive(Default)]
    struct Findings {
        kinds: BTreeMap<&'static str, (usize, String)>,
    }

    impl Findings {
        fn note(&mut self, kind: &'static str, at: &str, detail: impl FnOnce() -> String) {
            let first = self
                .kinds
                .entry(kind)
                .or_insert_with(|| (0, format!("{at}: {}", detail())));
            first.0 += 1;
        }

        fn add(&mut self, other: Findings) {
            for (kind, (count, first)) in other.kinds {
                self.kinds.entry(kind).or_insert((0, first)).0 += count;
            }
        }

        fn none(self) {
            let said: Vec<String> = self
                .kinds
                .iter()
                .map(|(kind, (count, first))| format!("{kind}: {count} times, first at {first}"))
                .collect();
            assert!(
                said.is_empty(),
                "following by revision is not reading anew:\n{}",
                said.join("\n")
            );
        }
    }

    /// A client that follows a conversation by revision, as the apps do
    /// (`static/lib/conversation-sync.js`): it asks what is newer than its cursor, page after
    /// page while there is more, and puts each row it is given in the place of the one with
    /// its id, unless it holds that one at a higher revision; a row it did not have it puts
    /// after everything it has. Told that its conversation ended, it drops everything and
    /// reads the conversation anew: the newest page, then pages before the oldest row it has
    /// while there are more, each before what it has.
    ///
    /// What a client is promised about order, and what is compared of it: a page read anew,
    /// the newest or an older one, is in the order a chat shows (a conversation read anew in
    /// pages is in the order it is in when read in one); a page of changes is ascending by
    /// revision, as `docs/protocol.md` says, each row above the cursor it was asked after and
    /// none newer than the page's own cursor, and one pass gives a row once; a cursor never
    /// goes back. A follower that takes the newest row's revision for its cursor, as a client
    /// that trusts that promise may, holds what a reload reads too. Where a row a client was
    /// given as a change stands among the rows it had is the client's own, and is not
    /// compared.
    struct Follower {
        which: Which,
        limit: usize,
        cursor: u64,
        order: Vec<String>,
        rows: HashMap<String, Versioned>,
        /// What its last catching up came to: how many rows it was given, whether it was told
        /// its conversation ended, whether it read the conversation anew.
        given: usize,
        told: bool,
        anew: bool,
        /// It takes the revision of the newest row of a page for its cursor, where the page
        /// has a row, and not the page's own cursor.
        by_rows: bool,
    }

    impl Follower {
        fn new(which: Which, limit: usize) -> Self {
            Self {
                by_rows: false,
                which,
                limit,
                cursor: 0,
                order: Vec::new(),
                rows: HashMap::new(),
                given: 0,
                told: false,
                anew: false,
            }
        }

        fn name(&self) -> String {
            let which = match self.which {
                Which::All => "all",
                Which::WithoutAutomated => "without automated",
                Which::WithoutCoordination => "without coordination",
                Which::WithoutAutomatedOrCoordination => "without automated or coordination",
                Which::Chat { .. } => "chat",
            };
            let cursor = if self.by_rows {
                ", the newest row's revision its cursor"
            } else {
                ""
            };
            format!("{which}, {} a page{cursor}", self.limit)
        }

        fn follow(&mut self, actor: &Actor, at: &str, found: &mut Findings) {
            (self.given, self.told, self.anew) = (0, false, false);
            if self.cursor == 0 {
                // A client that holds nothing asks for the newest page (`after_revision=0`).
                return self.read_anew(actor, at, found);
            }
            let mut given = HashSet::new();
            for _ in 0..10_000 {
                let page = actor.after_of(self.cursor, self.limit, self.which).unwrap();
                if page.ended_for(self.cursor) {
                    self.told = true;
                    return self.read_anew(actor, at, found);
                }
                if page
                    .entries
                    .windows(2)
                    .any(|pair| pair[0].revision >= pair[1].revision)
                {
                    let (cursor, limit) = (self.cursor, self.limit);
                    found.note(NOT_ASCENDING, at, || {
                        // Each row: id, position and place of its revision, its tools, whether
                        // it was said along the way, the row that closed its turn, live.
                        let rows: Vec<_> = page
                            .entries
                            .iter()
                            .map(|row| {
                                let closes = row.turn.as_ref().map(|end| end.closes.clone());
                                let (at, place) = (row.revision >> 20, row.revision & 0xF_FFFF);
                                let tools = row.tools.len();
                                (
                                    row.entry.id(),
                                    at,
                                    place,
                                    tools,
                                    row.commentary,
                                    closes,
                                    row.live,
                                )
                            })
                            .collect();
                        format!("{limit} a page after position {}: {rows:?}", cursor >> 20)
                    });
                }
                if page.has_more && page.entries.is_empty() {
                    found.note(EMPTY, at, || format!("after {}", self.cursor));
                }
                let newest = page.entries.iter().map(|row| row.revision).max();
                for row in page.entries {
                    self.given += 1;
                    let id = row.entry.id().to_string();
                    if !given.insert(id.clone()) {
                        found.note(TWICE, at, || id.clone());
                    }
                    if row.revision > page.latest_revision {
                        found.note(ABOVE_CURSOR, at, || {
                            format!(
                                "{id} at {}, the page's cursor {}",
                                row.revision, page.latest_revision
                            )
                        });
                    }
                    if row.revision <= self.cursor {
                        found.note(AT_OR_BELOW, at, || {
                            format!("{id} at {} after {}", row.revision, self.cursor)
                        });
                    }
                    match self.rows.get(&id) {
                        None => {
                            self.order.push(id.clone());
                            self.rows.insert(id, row);
                        }
                        Some(held) if row.revision >= held.revision => {
                            self.rows.insert(id, row);
                        }
                        Some(held) => found.note(LOWER, at, || {
                            format!("{id}: held at {}, given at {}", held.revision, row.revision)
                        }),
                    }
                }
                if page.latest_revision < self.cursor {
                    found.note(BACK, at, || {
                        format!("from {} to {}", self.cursor, page.latest_revision)
                    });
                }
                let next = match newest {
                    Some(newest) if self.by_rows => newest,
                    _ => page.latest_revision,
                };
                self.cursor = self.cursor.max(next);
                if !page.has_more {
                    return;
                }
            }
            panic!("{at}: a conversation that is never caught up with");
        }

        fn read_anew(&mut self, actor: &Actor, at: &str, found: &mut Findings) {
            self.anew = true;
            self.order.clear();
            self.rows.clear();
            let page = actor.tail_of(self.limit, self.which).unwrap();
            self.cursor = page.latest_revision;
            let mut more = page.has_more;
            for row in page.entries {
                self.given += 1;
                let id = row.entry.id().to_string();
                if !self.rows.contains_key(&id) {
                    self.order.push(id.clone());
                }
                self.rows.insert(id, row);
            }
            for _ in 0..10_000 {
                let Some(oldest) = self.order.first().cloned().filter(|_| more) else {
                    return;
                };
                let Some(older) = actor.before_of(&oldest, self.limit, self.which).unwrap() else {
                    return found.note(STUCK, at, || format!("no page before {oldest}"));
                };
                more = older.has_more;
                let mut before = Vec::new();
                for row in older.entries {
                    let id = row.entry.id().to_string();
                    if let std::collections::hash_map::Entry::Vacant(place) =
                        self.rows.entry(id.clone())
                    {
                        before.push(id);
                        place.insert(row);
                    }
                }
                if before.is_empty() && more {
                    // The client would ask for the same page again, and again.
                    let limit = self.limit;
                    return found.note(STUCK, at, || {
                        format!("{limit} a page: before {oldest}, nothing new")
                    });
                }
                self.given += before.len();
                before.append(&mut self.order);
                self.order = before;
            }
            panic!("{at}: a conversation that is never read to its beginning");
        }

        /// Compares what this follower holds with what a reload reads.
        fn compare(&self, reload: &Page, at: &str, found: &mut Findings) {
            let at = format!("{at}, {}", self.name());
            let mut read = HashSet::new();
            for row in &reload.entries {
                let id = row.entry.id();
                read.insert(id);
                match self.rows.get(id) {
                    None => found.note(MISSING, &at, || id.to_string()),
                    Some(held) if shows(held) != shows(row) => {
                        let kind = if held.revision >= row.revision {
                            SAME_REVISION
                        } else {
                            NOT_GIVEN
                        };
                        found.note(kind, &at, || {
                            format!(
                                "{id}: held at {} as {:?}; a reload reads it at {} as {:?}",
                                held.revision,
                                shows(held),
                                row.revision,
                                shows(row)
                            )
                        });
                    }
                    Some(held) if held.ts_ms != row.ts_ms => found.note(TIME, &at, || {
                        format!("{id}: held at {}, a reload reads {}", held.ts_ms, row.ts_ms)
                    }),
                    Some(_) => {}
                }
            }
            for id in &self.order {
                if !read.contains(id.as_str()) {
                    found.note(GONE, &at, || id.clone());
                }
            }
            if self.anew {
                let reloaded: Vec<&str> = reload.entries.iter().map(|row| row.entry.id()).collect();
                if self.order != reloaded {
                    found.note(ORDER, &at, || {
                        format!("{:?}; in one page {reloaded:?}", self.order)
                    });
                }
            }
        }
    }

    fn watcher() -> Origin {
        Origin::Trigger {
            name: "watcher".to_string(),
        }
    }

    /// One agent, the tool it runs, the clients that follow its conversation, and what they
    /// found.
    struct Walk {
        world: World,
        actor: Option<Actor>,
        name: String,
        claude: bool,
        n: u64,
        /// Claude: the message being streamed, and the calls it makes.
        open: Option<String>,
        pending: Vec<String>,
        /// The calls that have not returned.
        running: Vec<String>,
        helpers: HelperRows,
        /// How many times the Host was told it carried the conversation over.
        carried: usize,
        followers: Vec<Follower>,
        found: Findings,
        steps: usize,
    }

    impl Walk {
        fn new(name: &str, claude: bool) -> Self {
            let mut world = World::new(name);
            world.backend = if claude {
                Arc::new(Claude::new())
            } else {
                Arc::new(LetsGo(Scripted::echo()))
            };
            let actor = world.open();
            let mut followers = Vec::new();
            for which in [Which::All, Which::WithoutAutomated] {
                for limit in [1, 2, 3] {
                    followers.push(Follower::new(which, limit));
                }
                for limit in [1, 2] {
                    let by_rows = Follower::new(which, limit);
                    followers.push(Follower {
                        by_rows: true,
                        ..by_rows
                    });
                }
            }
            Self {
                world,
                actor: Some(actor),
                name: name.to_string(),
                claude,
                n: 0,
                open: None,
                pending: Vec::new(),
                running: Vec::new(),
                helpers: HelperRows::default(),
                carried: 0,
                followers,
                found: Findings::default(),
                steps: 0,
            }
        }

        fn actor(&self) -> &Actor {
            self.actor.as_ref().unwrap()
        }

        fn next(&mut self) -> u64 {
            self.n += 1;
            self.n
        }

        /// The turn a shim runs.
        fn live(&self) -> Option<u64> {
            self.world.shims.keys().next_back().copied()
        }

        /// Every follower catches up, and holds what a reload reads.
        fn check(&mut self, what: &str) {
            self.steps += 1;
            let at = format!("{} step {} ({what})", self.name, self.steps);
            let actor = self.actor.as_ref().unwrap();
            for follower in &mut self.followers {
                follower.follow(actor, &at, &mut self.found);
                let reload = actor.tail_of(1_000_000, follower.which).unwrap();
                follower.compare(&reload, &at, &mut self.found);
            }
        }

        fn every(&self, holds: impl Fn(&Follower) -> bool) -> bool {
            self.followers.iter().all(holds)
        }

        /// The rows a reload reads.
        fn reload(&self) -> Vec<Versioned> {
            self.actor().tail_of(1_000_000, Which::All).unwrap().entries
        }

        fn hint(&mut self) {
            let actor = self.actor.as_mut().unwrap();
            let out = self.world.hint(actor);
            self.carried += out.carried.len();
        }

        fn line(&mut self, turn: u64, line: serde_json::Value) {
            self.world.says(turn, &line.to_string());
        }

        fn stream(&mut self, turn: u64, event: serde_json::Value) {
            self.line(turn, json!({"type": "stream_event", "event": event}));
        }

        /// Claude: the message being streamed, begun when there is none.
        fn message(&mut self, turn: u64) -> String {
            if let Some(open) = &self.open {
                return open.clone();
            }
            let id = format!("m{}", self.next());
            let start = json!({"type": "message_start", "message": {"id": format!("msg_{id}")}});
            self.stream(turn, start);
            let text = json!({"type": "text", "text": ""});
            let block = json!({"type": "content_block_start", "index": 0, "content_block": text});
            self.stream(turn, block);
            self.open = Some(id.clone());
            id
        }

        fn import(&mut self) -> bool {
            let now = self.world.tick();
            let cell = json!({"id": "imp-cell", "kind": "subagents", "ephemeral": true,
                              "status": "running", "summary": "a helper", "lines": []});
            let rows = vec![
                ImportedRow {
                    id: "imp-1".to_string(),
                    ts_ms: 100,
                    row: json!({"id": "imp-1", "role": "user", "text": "from before"}),
                },
                ImportedRow {
                    id: "imp-2".to_string(),
                    ts_ms: 200,
                    row: json!({"id": "imp-2", "role": "assistant", "text": "its answer",
                                "display_cells": [cell]}),
                },
            ];
            let actor = self.actor.as_mut().unwrap();
            let (taken, out) = actor.import("elsewhere", None, rows, now).unwrap();
            self.world.carry_out(actor, out);
            if taken.is_ok() {
                let (_, out) = actor.resume("user", now).unwrap();
                self.world.carry_out(actor, out);
            }
            taken.is_ok()
        }

        fn send(&mut self, admission: Admission, origin: Origin) -> String {
            let n = self.next();
            let id = format!("u-{n}");
            let said = Message {
                origin,
                ..message(&id, &format!("message {n}"))
            };
            let now = self.world.tick();
            let actor = self.actor.as_mut().unwrap();
            let (_, out) = actor.send(&said, admission, now).unwrap();
            self.world.carry_out(actor, out);
            id
        }

        /// More of a reply: written, not stored.
        fn say(&mut self) -> bool {
            let Some(turn) = self.live() else {
                return false;
            };
            let n = self.next();
            if self.claude {
                self.message(turn);
                let delta = json!({"type": "text_delta", "text": format!("word {n} ")});
                self.stream(
                    turn,
                    json!({"type": "content_block_delta", "index": 0, "delta": delta}),
                );
            } else {
                self.line(turn, json!({"say": format!("word {n}")}));
            }
            self.hint();
            true
        }

        /// A reply is stored: Claude's message stops, the scripted tool says a whole reply.
        fn store(&mut self) -> bool {
            let Some(turn) = self.live() else {
                return false;
            };
            let n = self.next();
            if self.claude {
                if self.open.is_none() {
                    self.message(turn);
                    let delta = json!({"type": "text_delta", "text": format!("said {n}")});
                    self.stream(
                        turn,
                        json!({"type": "content_block_delta", "index": 0, "delta": delta}),
                    );
                }
                self.stream(turn, json!({"type": "message_stop"}));
                self.open = None;
                let mut stored = std::mem::take(&mut self.pending);
                self.running.append(&mut stored);
            } else {
                self.line(turn, json!({"reply": format!("said {n}")}));
            }
            self.hint();
            true
        }

        /// A tool is called: Claude's on the message being streamed (a helper, when asked),
        /// the scripted tool's as a row by itself.
        fn call(&mut self, helper: bool) -> bool {
            let Some(turn) = self.live() else {
                return false;
            };
            let id = format!("t{}", self.next());
            if self.claude {
                let message = self.message(turn);
                let block = if helper {
                    json!({"type": "tool_use", "id": id, "name": "Agent",
                           "input": {"description": format!("helper {id}"), "prompt": "look"}})
                } else {
                    json!({"type": "tool_use", "id": id, "name": "Bash",
                           "input": {"command": "ls"}})
                };
                let whole = json!({"type": "assistant",
                                   "message": {"id": format!("msg_{message}"), "content": [block]}});
                self.line(turn, whole);
                self.pending.push(id);
            } else {
                self.line(
                    turn,
                    json!({"tool": "Bash", "id": id, "input": {"command": "ls"}}),
                );
                self.running.push(id);
            }
            self.hint();
            true
        }

        /// A call that runs returns.
        fn give_back(&mut self, which: usize) -> bool {
            let Some(turn) = self.live().filter(|_| !self.running.is_empty()) else {
                return false;
            };
            let id = self.running.remove(which % self.running.len());
            let output = format!("out {}", self.next());
            if self.claude {
                claude_returns(&mut self.world, turn, &id, &output, false);
            } else {
                self.line(turn, json!({"done": id, "output": output}));
            }
            self.hint();
            true
        }

        fn forget_turn(&mut self) {
            self.open = None;
            self.pending.clear();
            self.running.clear();
        }

        /// The turn ends as it should; the next one that waits begins.
        fn end_turn(&mut self) -> bool {
            let Some(turn) = self.live() else {
                return false;
            };
            if self.claude {
                if self.open.take().is_some() {
                    self.stream(turn, json!({"type": "message_stop"}));
                }
                let result = json!({"type": "result", "subtype": "success", "is_error": false, "result": ""});
                self.line(turn, result);
            }
            self.world.exits(turn, Some(0), None);
            self.forget_turn();
            self.hint();
            true
        }

        /// The user stops the agent: the turn's tool goes by the signal, and what waits is held.
        fn stop(&mut self) -> bool {
            let now = self.world.tick();
            let actor = self.actor.as_mut().unwrap();
            let (_, out) = actor.stop("user", now).unwrap();
            self.world.carry_out(actor, out);
            if let Some(turn) = self.live() {
                self.world.exits(turn, None, Some(15));
                self.forget_turn();
                self.hint();
            }
            true
        }

        fn resume(&mut self) -> bool {
            let now = self.world.tick();
            let actor = self.actor.as_mut().unwrap();
            let (resumed, out) = actor.resume("user", now).unwrap();
            self.world.carry_out(actor, out);
            resumed
        }

        fn start_again(&mut self) -> bool {
            let now = self.world.tick();
            let actor = self.actor.as_mut().unwrap();
            let (started, out) = actor.start_again(now).unwrap();
            self.world.carry_out(actor, out);
            started
        }

        /// The Host is restarted; a turn's tool goes on.
        fn restart(&mut self) -> bool {
            drop(self.actor.take());
            self.actor = Some(self.world.open());
            self.helpers = HelperRows::default();
            true
        }

        /// The scripted tool names its conversation: one it lets go of (`gone-…`) and, when it
        /// had one of those, another, which the Host carries the conversation over to.
        fn bind(&mut self) -> bool {
            let Some(turn) = self.live().filter(|_| !self.claude) else {
                return false;
            };
            let n = self.next();
            let had = self.actor().status().backend_session;
            let name = match had {
                Some(had) if had.starts_with("gone-") => format!("s-{n}"),
                _ => format!("gone-{n}"),
            };
            self.line(turn, json!({"session": name}));
            self.hint();
            true
        }

        /// What a helper's cells show changes: they are read again.
        fn refresh(&mut self) -> bool {
            let pass = self.next();
            let now = self.world.tick();
            let actor = self.actor.as_mut().unwrap();
            if !actor.track_helpers(&mut self.helpers).unwrap() {
                return false;
            }
            let out = actor
                .refresh_helpers(&mut self.helpers, true, now, |cell, _, _| {
                    cell["summary"] = json!(format!("pass {pass}"));
                })
                .unwrap();
            self.world.carry_out(actor, out);
            true
        }
    }

    #[test]
    fn a_follower_by_revision_holds_what_a_reload_reads_after_every_change() {
        let mut walk = Walk::new("follow-scripted", false);
        walk.name = "scripted case".to_string();
        assert!(walk.import());
        walk.check("rows imported, one with a helper's cells");
        assert!(walk.refresh());
        walk.check("the imported helper's cells change");
        walk.send(Admission::Queue, Origin::User);
        walk.check("a message");
        walk.say();
        walk.check("a reply being written");
        walk.say();
        walk.check("more of it: a revision in between");
        walk.call(false);
        walk.check("a call that is a row by itself; the reply before it is stored");
        walk.bind();
        walk.check("the tool names its conversation");
        walk.send(Admission::Queue, Origin::User);
        walk.check("a message that waits in the conversation");
        walk.send(Admission::Later, Origin::User);
        walk.check("a message left for later: in the queue, not in the conversation");
        walk.send(Admission::Queue, watcher());
        walk.check("a message a watcher began");
        walk.give_back(0);
        walk.check("the call ends: its row is written again");
        walk.say();
        walk.check("a reply being written after the call");
        walk.end_turn();
        walk.check("the turn ends on the row that closed it; the next begins");
        let carried = walk.carried;
        walk.bind();
        walk.check("the tool names another conversation: the Host carries it over");
        assert_eq!(walk.carried, carried + 1, "the Host was told of the carry");
        assert!(
            walk.every(|follower| follower.given == 0 && !follower.told),
            "a carry changes no row, and nobody who follows is told anything"
        );
        walk.end_turn();
        walk.check("a turn that said nothing ends on its message");
        walk.say();
        walk.check("the message left for later has its turn: in the conversation now");
        walk.end_turn();
        walk.check("its turn ends");
        walk.say();
        walk.check("the watcher's turn says something");
        walk.end_turn();
        walk.check("the watcher's turn ends");
        let rows = walk.reload();
        assert!(rows.iter().any(|row| matches!(&row.entry,
            Entry::Tool(call) if call.reply.is_none() && call.status == ToolStatus::Ok)));
        assert!(rows.iter().any(|row| row.turn.is_some()));
        assert!(rows.iter().any(|row| row.entry.origin_name() == "watcher"));

        // Started again with a message that was said already, and with nothing.
        walk.send(Admission::Queue, Origin::User);
        walk.say();
        walk.call(false);
        walk.check("a message, and its turn says something and calls a tool");
        walk.send(Admission::Queue, Origin::User);
        walk.check("a message that waits");
        walk.stop();
        walk.check("the user stops the agent: the call is cut off, the message that waits is held");
        assert!(walk.start_again());
        walk.check("started again: the message said already is written anew");
        assert!(
            walk.every(|follower| follower.told),
            "whoever follows is told the conversation it holds ended"
        );
        walk.resume();
        walk.check("resumed: the message's turn begins");
        walk.say();
        walk.end_turn();
        walk.check("its turn ends");
        assert!(walk.start_again());
        walk.check("started again with nothing");
        assert!(walk.every(|follower| follower.told));
        assert!(walk.reload().is_empty());

        // A restart while a reply is being written and a call runs.
        walk.send(Admission::Queue, Origin::User);
        walk.say();
        walk.check("a reply being written");
        walk.call(false);
        walk.check("a call that runs");
        walk.restart();
        walk.check("the Host is restarted");
        walk.give_back(0);
        walk.check("the call ends after the restart: written again, at its first time");
        walk.say();
        walk.check("more of the reply");
        walk.end_turn();
        walk.check("the turn ends");

        // A message while a reply is being written, before anyone caught up: it is stored
        // after the reply took its revision, and one page gives both, in revision order.
        walk.send(Admission::Queue, Origin::User);
        walk.check("a message");
        walk.say();
        walk.send(Admission::Queue, Origin::User);
        walk.check("a reply being written, and a message while it is");
        walk.say();
        walk.end_turn();
        walk.check("the turn ends; the message's begins");
        walk.end_turn();
        walk.check("and ends");

        // A reader that holds a cursor this conversation never reached, another
        // conversation's: above the head and above where this one begins. It is told, and
        // reads what a reload reads.
        let actor = walk.actor.as_ref().unwrap();
        let mut stranger = Follower::new(Which::All, 2);
        stranger.cursor = actor.head_revision() + 1_000 * clarp_actor::conversation::REVISION_STEP;
        assert!(stranger.cursor > actor.begins_after());
        let at = "a reader of another conversation";
        stranger.follow(actor, at, &mut walk.found);
        assert!(
            stranger.told,
            "a reader above the head is told its conversation ended"
        );
        let reload = actor.tail_of(1_000_000, Which::All).unwrap();
        stranger.compare(&reload, at, &mut walk.found);
        walk.found.none();
    }

    #[test]
    fn a_follower_by_revision_holds_what_a_reload_reads_of_a_claude_turn() {
        let mut walk = Walk::new("follow-claude", true);
        walk.name = "claude case".to_string();
        walk.send(Admission::Queue, Origin::User);
        walk.check("a message");
        // A reader that reads once now, and then not until the end: far behind by then.
        let mut behind = Follower::new(Which::All, 2);
        behind.follow(walk.actor.as_ref().unwrap(), "far behind", &mut walk.found);
        walk.say();
        walk.check("a reply being written");
        walk.call(false);
        walk.check("its message calls a tool");
        walk.store();
        walk.check("the message is stored with its tool's use");
        walk.give_back(0);
        walk.check("the tool returns: the reply changes by its part");
        walk.call(true);
        walk.check("the next message calls a helper");
        walk.store();
        walk.check("stored: the reply before it was said along the way");
        assert!(walk.reload().iter().any(|row| row.commentary));
        assert!(walk.refresh());
        walk.check("the helper's cells change");
        assert!(walk.reload().iter().any(|row| row.tools.iter().any(|call| {
            call.cell.as_ref().is_some_and(|cell| {
                cell["summary"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("pass "))
            })
        })));
        walk.give_back(0);
        walk.check("the helper returns");
        walk.say();
        walk.store();
        walk.check("the last message");
        walk.end_turn();
        walk.check("the turn ends on the row that closed it");
        walk.send(Admission::Queue, watcher());
        walk.say();
        walk.end_turn();
        walk.check("a watcher's turn");
        walk.send(Admission::Queue, Origin::User);
        walk.call(false);
        walk.store();
        walk.check("a call that runs");
        walk.stop();
        walk.check("the user stops: the call is cut off, and its reply changes");
        walk.resume();
        walk.check("resumed");
        walk.end_turn();
        walk.check("the turn ends");

        // A reply with more parts than a page holds: its message calls five tools, and each
        // returns. A page of two that reads only its parts gives no row of its own; the Host
        // reads on to the page that reaches the reply's newest part.
        walk.send(Admission::Queue, Origin::User);
        walk.say();
        for _ in 0..5 {
            walk.call(false);
        }
        walk.store();
        for _ in 0..5 {
            walk.give_back(0);
        }
        walk.check("a reply with more parts than a page holds");
        let actor = walk.actor.as_ref().unwrap();
        let at = "a reader far behind";
        behind.follow(actor, at, &mut walk.found);
        let reload = actor.tail_of(1_000_000, Which::All).unwrap();
        behind.compare(&reload, at, &mut walk.found);
        walk.found.none();
    }

    /// A small generator of numbers, the same for the same seed (xorshift64*).
    struct Dice(u64);

    impl Dice {
        fn new(seed: u64) -> Self {
            Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
        }

        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) as usize % n
        }
    }

    const MOVES: &[(&str, usize)] = &[
        ("a message", 4),
        ("a message for later", 2),
        ("a watcher's message", 2),
        ("more of a reply", 5),
        ("a reply stored", 3),
        ("a call", 4),
        ("a helper called", 2),
        ("a call returns", 4),
        ("the turn ends", 4),
        ("the user stops", 1),
        ("resumed", 2),
        ("started again", 1),
        ("the Host restarts", 1),
        ("the tool names a conversation", 2),
        ("a helper's cells change", 2),
    ];

    fn walk(seed: u64, claude: bool) -> Findings {
        let tool = if claude { "claude" } else { "scripted" };
        let mut walk = Walk::new(&format!("walk-{tool}-{seed}"), claude);
        walk.name = format!("{tool} walk, seed {seed}");
        let mut dice = Dice::new(seed);
        if dice.below(2) == 0 && walk.import() {
            walk.check("rows imported");
        }
        let total: usize = MOVES.iter().map(|(_, weight)| weight).sum();
        for _ in 0..80 {
            let mut pick = dice.below(total);
            let (what, _) = MOVES
                .iter()
                .find(|(_, weight)| {
                    let here = pick < *weight;
                    pick = pick.saturating_sub(*weight);
                    here
                })
                .unwrap();
            let which = dice.below(8);
            let did = match *what {
                "a message" => !walk.send(Admission::Queue, Origin::User).is_empty(),
                "a message for later" => !walk.send(Admission::Later, Origin::User).is_empty(),
                "a watcher's message" => !walk.send(Admission::Queue, watcher()).is_empty(),
                "more of a reply" => walk.say(),
                "a reply stored" => walk.store(),
                "a call" => walk.call(false),
                "a helper called" => walk.call(true),
                "a call returns" => walk.give_back(which),
                "the turn ends" => walk.end_turn(),
                "the user stops" => walk.stop(),
                "resumed" => walk.resume(),
                "started again" => walk.start_again(),
                "the Host restarts" => walk.restart(),
                "the tool names a conversation" => walk.bind(),
                _ => walk.refresh(),
            };
            walk.check(if did { what } else { "nothing" });
        }
        // Every turn ends, and whoever follows catches up once more.
        while walk.end_turn() {
            walk.check("the turn ends");
        }
        walk.found
    }

    #[test]
    fn a_follower_by_revision_holds_what_a_reload_reads_on_walks_of_every_move() {
        let mut found = Findings::default();
        for seed in [1, 2, 3, 5, 8, 13, 21, 34, 55, 89] {
            for claude in [false, true] {
                found.add(walk(seed, claude));
            }
        }
        found.none();
    }
}

/// Imported messages acquire the revisions of the receiving log. Compare the
/// reference's cursors and citations at the corresponding revision in that log.
fn bookkeeping_revisions(value: &mut serde_json::Value, revisions: &BTreeMap<i64, i64>) {
    match value {
        serde_json::Value::Array(rows) => {
            for v in rows {
                bookkeeping_revisions(v, revisions);
            }
        }
        serde_json::Value::Object(fields) => {
            for (key, v) in fields {
                if matches!(
                    key.as_str(),
                    "revision" | "current_revision" | "after_message" | "message_through"
                ) && v.as_i64().is_some_and(|n| revisions.contains_key(&n))
                {
                    *v = json!(revisions[&v.as_i64().unwrap()]);
                } else {
                    bookkeeping_revisions(v, revisions);
                }
            }
        }
        serde_json::Value::String(s) => {
            if let Some(raw) = s.strip_prefix("message:u-note@")
                && let Ok(n) = raw.parse::<i64>()
            {
                // A source pin is relative to the cited row, not to another message.
                *s = format!("message:u-note@{}", revisions[&1] + n - 1);
            }
        }
        _ => {}
    }
}

fn bookkeeping_imported_row(row: &clarp_actor::conversation::Versioned) -> serde_json::Value {
    match &row.entry {
        Entry::Imported(import) => import.row.clone(),
        _ => panic!("expected imported fixture row"),
    }
}

#[test]
fn a_principals_actor_observes_and_commits_as_the_python_bookkeeper_does() {
    use clarp_actor::{
        Kept,
        bookkeeping::Batch,
        delegation::{Binding, Transition},
    };
    use clarp_kernel::goals::{GoalBook, Owner};
    use serde_json::Value;
    let f: Value = serde_json::from_str(include_str!(
        "../../clarp-kernel/tests/fixtures/goal-bookkeeping.json"
    ))
    .unwrap();
    let mut world = World::new("bookkeeping-batches");
    world.profile.agent_id = "owner".into();
    let mut actor = world.open();
    let pid = f["plan"].as_str().unwrap();
    let did = f["delegation"].as_str().unwrap();
    let messages = f["messages"].as_array().unwrap();
    let rows = messages
        .iter()
        .map(|row| ImportedRow {
            id: row["message_id"].as_str().unwrap().into(),
            ts_ms: 20000,
            row: row.clone(),
        })
        .collect();
    let (taken, _) = actor
        .import("fixture", Some("native".into()), rows, 20000)
        .unwrap();
    assert_eq!(taken.unwrap(), 3);
    let mut revisions = messages
        .iter()
        .map(|m| {
            (
                m["revision"].as_i64().unwrap(),
                actor
                    .row(m["message_id"].as_str().unwrap())
                    .unwrap()
                    .unwrap()
                    .revision as i64,
            )
        })
        .collect::<BTreeMap<_, _>>();
    // The explicit far-future cursor must also lie past every imported local row.
    revisions.insert(100_000, i64::MAX - 1);
    let owner = Owner {
        agent_id: "owner",
        session: "owner",
    };
    let doc = json!({"plan_id":pid,"name":"proof","revision":1,"format":"markdown","content":"fixture","reason":"fixture","updated_at":20000});
    let change = GoalBook::new()
        .taken_over(owner, &f["seed"], &[doc])
        .unwrap();
    let first: clarp_kernel::goals::ledger::Event =
        serde_json::from_value(f["observe"][0]["result"]["goal_events"][0].clone()).unwrap();
    actor
        .keep(
            &Kept {
                goal: Some(&change),
                imported_events: Some(&[first]),
                import_high: 2,
                ..Kept::default()
            },
            20000,
        )
        .unwrap();
    actor
        .change_delegation(
            Transition::Start {
                binding: Binding {
                    delegation_id: did.into(),
                    delegate_agent_id: "helper".into(),
                },
            },
            21000,
        )
        .unwrap();
    let compare_page = |actor: &Actor, case: &Value| {
        let mut opts = case["options"].clone();
        let mut wanted = case["result"].clone();
        bookkeeping_revisions(&mut opts, &revisions);
        // Only message revisions change when the transcript is imported.
        bookkeeping_revisions(&mut wanted["messages"], &revisions);
        if let Some(n) = wanted["message_through"]
            .as_i64()
            .and_then(|n| revisions.get(&n))
        {
            wanted["message_through"] = json!(n);
        }
        let got = actor
            .observe_books(did, "helper", 0, &opts, bookkeeping_imported_row)
            .unwrap()
            .unwrap();
        assert_eq!(got, wanted, "options {opts}");
    };
    let pages = f["observe"].as_array().unwrap();
    for page in &pages[..pages.len() - 1] {
        compare_page(&actor, page);
    }
    let mut high = 1;
    for case in f["record"].as_array().unwrap() {
        if case["credential"] == false || case["caller"] != "helper" {
            continue;
        } // Checked at the signed Host door.
        let mut data = case["options"].clone();
        data["entries"] = case["entries"].clone();
        bookkeeping_revisions(&mut data, &revisions);
        let b = Batch {
            id: did,
            caller: "helper",
            plan: case["plan"].as_str().unwrap(),
            wake: case["wake"].as_str().unwrap(),
            now: case["now"].as_i64().unwrap(),
            initial_message: 0,
            created_at: 21000,
            data: &data,
        };
        let before = actor.applied_bookkeeping(did, 0).unwrap();
        let result = actor.record_books(&b, bookkeeping_imported_row).unwrap();
        match result {
            Err(e) => {
                assert_eq!(case["error"], e.to_string(), "{case}");
                assert_eq!(case["exit"], e.tool_exit());
                assert_eq!(
                    json!(before),
                    json!(actor.applied_bookkeeping(did, 0).unwrap())
                );
            }
            Ok((applied, state, _)) => {
                assert!(case["error"].is_null(), "{case}");
                let expected = &case["result"]["delegation"];
                assert_eq!(case["result"]["applied"], applied);
                assert_eq!(json!(state.last_applied_at), expected["last_applied_at"]);
                assert_eq!(json!(state.unapplied_since), expected["unapplied_since"]);
                assert_eq!(
                    json!(state.goal_event_through),
                    expected["goal_event_through"]
                );
                let through = expected["message_through"].as_i64().unwrap();
                assert_eq!(
                    state.message_through,
                    *revisions.get(&through).unwrap_or(&through)
                );
            }
        }
        let (rows, _) = actor.goal_events(pid, high, 500).unwrap();
        assert_eq!(rows.len(), case["events"].as_array().unwrap().len());
        for (row, e) in rows.iter().zip(case["events"].as_array().unwrap()) {
            let mut expected = e.clone();
            expected.as_object_mut().unwrap().remove("actor_session");
            bookkeeping_revisions(&mut expected["source_refs"], &revisions);
            if let Some(sources) = expected["new"]
                .get_mut("sources")
                .and_then(Value::as_array_mut)
            {
                for source in sources {
                    bookkeeping_revisions(source, &revisions);
                }
            }
            assert_eq!(json!(row), expected, "wake {}", b.wake);
            high = row.event_id;
        }
        if b.wake == "propose" {
            drop(actor);
            actor = world.open();
        }
    }
    compare_page(&actor, pages.last().unwrap());
    let mut accounting = f["accounting"].clone();
    for entry in accounting.as_array_mut().unwrap() {
        bookkeeping_revisions(&mut entry["source_refs"], &revisions);
    }
    assert_eq!(
        actor.goals().get(pid, 22000).unwrap()["ledger"]["accounting"],
        accounting
    );
}

#[test]
fn a_cut_bookkeeping_append_keeps_its_ids_sources_and_progress_available_for_retry() {
    use clarp_actor::{
        Kept,
        bookkeeping::Batch,
        delegation::{Binding, Transition},
    };
    use clarp_kernel::goals::{GoalBook, Owner};
    use clarp_ports::log::{AgentLog, Item, Kinds, LogError, NewItem, Seq};
    use std::sync::atomic::AtomicBool;
    struct BookkeepingCut(Box<dyn AgentLog>, Arc<AtomicBool>);
    impl AgentLog for BookkeepingCut {
        fn append(&mut self, rows: &[NewItem]) -> Result<Seq, LogError> {
            if self.1.swap(false, Ordering::SeqCst) {
                return Err(LogError::Storage("cut bookkeeping commit".into()));
            }
            self.0.append(rows)
        }
        fn read_after(&self, s: Seq, k: Kinds, n: usize) -> Result<Vec<Item>, LogError> {
            self.0.read_after(s, k, n)
        }
        fn read_before(&self, s: Seq, k: Kinds, n: usize) -> Result<Vec<Item>, LogError> {
            self.0.read_before(s, k, n)
        }
        fn find(&self, key: &str) -> Result<Option<Item>, LogError> {
            self.0.find(key)
        }
        fn last_seq(&self) -> Result<Seq, LogError> {
            self.0.last_seq()
        }
    }
    let world = World::new("bookkeeping-cut");
    let dir = &world.profile.dir;
    let disk = || {
        world
            .engine
            .open(dir, standard_set("none").unwrap())
            .unwrap()
    };
    let cut = Arc::new(AtomicBool::new(false));
    let open = || {
        Actor::open(
            world.profile.clone(),
            world.backend.clone(),
            Box::new(BookkeepingCut(disk(), cut.clone())),
            1,
        )
        .unwrap()
        .0
    };
    let mut actor = open();
    let pid = "a1:plan";
    let change = GoalBook::new()
        .taken_over(
            Owner {
                agent_id: "a1",
                session: "owner",
            },
            &json!({"agent_id":"a1","plan_id":pid,"status":"active","goal":{"outcome":"Deliver"}}),
            &[],
        )
        .unwrap();
    actor
        .keep(
            &Kept {
                goal: Some(&change),
                imported_events: Some(&[]),
                ..Kept::default()
            },
            1,
        )
        .unwrap();
    let binding = Binding {
        delegation_id: "dg".into(),
        delegate_agent_id: "helper".into(),
    };
    actor
        .change_delegation(
            Transition::Start {
                binding: binding.clone(),
            },
            2,
        )
        .unwrap();
    let seq = disk().last_seq().unwrap();
    let data = json!({"goal_event_through":999,"entries":[{"type":"subgoal_propose","subgoal_id":"test","title":"Test"},{"type":"claim","text":"saw it","source_refs":["goal_event:1"]}]});
    let batch = Batch {
        id: "dg",
        caller: "helper",
        plan: pid,
        wake: "wake",
        created_at: 2,
        initial_message: 0,
        now: 3,
        data: &data,
    };
    cut.store(true, Ordering::SeqCst);
    assert!(
        actor
            .record_books(&batch, bookkeeping_imported_row)
            .is_err()
    );
    assert_eq!(disk().last_seq().unwrap(), seq);
    drop(actor);
    let mut actor = open();
    assert_eq!(actor.next_goal_event_id().unwrap(), 1);
    assert!(actor.goals().plan(pid).unwrap().subgoals.is_empty());
    assert!(
        actor
            .applied_bookkeeping("dg", 0)
            .unwrap()
            .last_applied_at
            .is_none()
    );
    let (n, applied, _) = actor
        .record_books(&batch, bookkeeping_imported_row)
        .unwrap()
        .unwrap();
    assert_eq!(n, 2);
    assert_eq!(applied.goal_event_through, 2);
    let (events, _) = actor.goal_events(pid, 0, 5).unwrap();
    assert_eq!(events[1].new["sources"][0]["status"], "exact");
    assert_eq!(
        actor
            .record_books(&batch, bookkeeping_imported_row)
            .unwrap()
            .unwrap()
            .0,
        0
    );
    actor
        .change_delegation(
            Transition::Stop {
                binding,
                reason: "done".into(),
            },
            4,
        )
        .unwrap();
    assert!(
        actor
            .observe_books("dg", "helper", 0, &json!({}), bookkeeping_imported_row)
            .unwrap()
            .is_none()
    );
    let before = disk().last_seq().unwrap();
    assert!(
        actor
            .record_books(&batch, bookkeeping_imported_row)
            .unwrap()
            .is_err()
    );
    assert_eq!(disk().last_seq().unwrap(), before);
}

#[test]
fn an_import_kept_before_bookkeeping_recovers_its_account_once() {
    use clarp_kernel::{
        goals::{GoalBook, Owner},
        journal::kind,
    };
    use clarp_ports::log::NewItem;
    use serde_json::Value;
    let mut world = World::new("books-older-import");
    let f: Value = serde_json::from_str(include_str!(
        "../../clarp-kernel/tests/fixtures/goal-bookkeeping.json"
    ))
    .unwrap();
    let id = f["plan"].as_str().unwrap();
    let plan = GoalBook::new()
        .taken_over(
            Owner {
                agent_id: "owner",
                session: "owner",
            },
            &f["seed"],
            &[],
        )
        .unwrap();
    let events: Vec<_> = f["record"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|case| case["events"].as_array().unwrap())
        .collect();
    let mut before = json!(GoalBook::new().record(&plan, 10));
    before.as_object_mut().unwrap().remove("accounting");
    before["event_count"] = json!(events.len());
    let item = |kind, key: String, value: &Value| {
        NewItem::new(kind, 10, serde_json::to_vec(value).unwrap()).keyed(key)
    };
    let mut rows = vec![
        item(kind::GOAL, format!("g-{id}"), &before),
        item(
            kind::GOAL_LEDGER,
            format!("ledger/tail/{id}"),
            &json!(events.len()),
        ),
        item(kind::GOAL_LEDGER, "ledger/installed".into(), &json!(true)),
    ];
    for (i, event) in events.into_iter().enumerate() {
        rows.push(item(
            kind::GOAL_LEDGER,
            format!("ledger/event/{id}/{}", i + 1),
            event,
        ));
    }
    let mut log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    log.append(&rows).unwrap();
    let actor = world.open();
    assert_eq!(
        actor.goals().get(id, 20).unwrap()["ledger"]["accounting"],
        f["accounting"]
    );
    drop(actor);
    let seq = log.last_seq().unwrap();
    let actor = world.open();
    assert_eq!(
        actor.goals().get(id, 30).unwrap()["ledger"]["accounting"],
        f["accounting"]
    );
    assert_eq!(seq, log.last_seq().unwrap());
}

#[test]
fn a_bookkeeping_page_counts_only_eligible_rows_before_each_limit() {
    use clarp_actor::{
        Kept,
        delegation::{Binding, Transition},
    };
    use clarp_kernel::goals::{GoalBook, Owner, ledger::Event};
    use serde_json::Value;
    let f: Value = serde_json::from_str(include_str!(
        "../../clarp-kernel/tests/fixtures/goal-bookkeeping.json"
    ))
    .unwrap();
    let scale = &f["scale"];
    let id = f["delegation"].as_str().unwrap();
    let mut world = World::new("bookkeeping-page");
    world.profile.agent_id = "owner".into();
    let mut actor = world.open();
    let rows = (0..505)
        .map(|i| {
            let key = format!("u-scale-{i}");
            let row = json!({"text": if i==0 {"x".repeat(4001)} else {"row".to_owned()},
                       "sender_agent_id":if matches!(i,1|128|257) {"helper"} else {""}});
            ImportedRow {
                id: key,
                ts_ms: 20,
                row,
            }
        })
        .collect();
    let (taken, _) = actor
        .import("fixture", Some("native".into()), rows, 20)
        .unwrap();
    assert_eq!(taken.unwrap(), 505);
    for plan in scale["plans"].as_array().unwrap() {
        let pid = plan[0].as_str().unwrap();
        let at = plan[1].as_i64().unwrap();
        let stored=GoalBook::new().taken_over(Owner{agent_id:"owner",session:"owner"},
            &json!({"agent_id":"owner","plan_id":pid,"status":"active","updated_at":at,"goal":{"outcome":"Fixture"}}),&[]).unwrap();
        let make_event = |n: &Value, own: bool| {
            serde_json::from_value::<Event>(json!({"plan_id":pid,"event_id":n,"at":at,
            "kind":"claim","subject":"goal","actor_kind":if own{"delegate"}else{"owner"},"actor_agent_id":if own{"helper"}else{"owner"},
            "delegation_id":if own{id}else{""},"basis":"","source_refs":[],"reason":"","new":null,"prior":null,"plan_revision":null})).unwrap()
        };
        let mut events = vec![make_event(&plan[2], false)];
        for extra in scale["extra"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e[0] == pid)
        {
            events.push(make_event(&extra[1], extra[2].as_bool().unwrap()));
        }
        actor
            .keep(
                &Kept {
                    goal: Some(&stored),
                    imported_events: Some(&events),
                    ..Kept::default()
                },
                at,
            )
            .unwrap();
    }
    actor
        .change_delegation(
            Transition::Start {
                binding: Binding {
                    delegation_id: id.into(),
                    delegate_agent_id: "helper".into(),
                },
            },
            50,
        )
        .unwrap();
    for page in scale["pages"].as_array().unwrap() {
        let got = actor
            .observe_books(
                id,
                "helper",
                0,
                &json!({"limit":page["limit"],"after_goal_event":scale["after"]}),
                bookkeeping_imported_row,
            )
            .unwrap()
            .unwrap();
        for (field, key) in [
            ("messages", "message_id"),
            ("goals", "plan_id"),
            ("goal_events", "event_id"),
        ] {
            let keys: Vec<_> = got[field]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| &r[key])
                .collect();
            let want = if field == "goal_events" {
                "events"
            } else {
                field
            };
            assert_eq!(json!(keys), page[want], "{} {field}", page["limit"]);
        }
        assert_eq!(
            got["messages"][0]["text"].as_str().unwrap().len() as u64,
            page["excerpt_length"].as_u64().unwrap()
        );
        assert_eq!(got["has_more"], page["more"]);
    }
}

#[test]
fn a_move_settles_a_parked_attempt_and_keeps_its_waiting_messages() {
    use clarp_kernel::agent_moves::{MOVED, Target};

    for account in [false, true] {
        let label = if account {
            "moved-account"
        } else {
            "moved-reconnect"
        };
        let mut world = World::new(label);
        if account {
            world.profile.accounts = clarp_kernel::recovery::Accounts::Select;
        }
        let mut actor = world.open();
        world.send(&mut actor, "u-running", "go", Admission::Queue);
        world.says(1, r#"{"session": "session-1"}"#);
        world.hint(&mut actor);
        world.send(&mut actor, "u-waiting", "later", Admission::Queue);
        if account {
            let out = actor.stop_for_an_account(world.tick()).unwrap();
            world.carry_out(&mut actor, out);
            world.exits(1, None, Some(15));
        } else {
            world.write(1, Line::Err("API Error: socket hang up".into()));
            world.exits(1, Some(1), None);
        }
        world.hint(&mut actor);
        let retry_at = actor.retry_at();
        assert!(if account {
            actor.waits_for_an_account().is_some()
        } else {
            retry_at.is_some()
        });

        let target = Target {
            host: "Destination".into(),
            id: "agent-y".into(),
        };
        let (receipt, out) = actor.set_move(Some(target), None, world.tick()).unwrap();
        assert!(receipt.changed);
        assert!(
            !out.actions
                .iter()
                .any(|action| matches!(action, Action::Launch(_)))
        );
        let status = actor.status();
        assert!(status.live.is_none());
        assert!(
            matches!(status.last.unwrap().outcome, Outcome::Interrupted { reason } if reason == MOVED)
        );
        assert_eq!(actor.queue().unwrap().len(), 1);
        assert!(actor.tail(5).unwrap().entries.iter().any(|row| {
            matches!(&row.entry, Entry::Notice(notice) if notice.text.starts_with("The agent moved to another Host"))
        }));
        let out = if account {
            actor.login_changed(world.tick()).unwrap()
        } else {
            actor.retry_due(retry_at.unwrap()).unwrap()
        };
        assert!(out.actions.is_empty());
        assert_eq!(actor.queue().unwrap().len(), 1);
    }
}

/// Issue 729: a turn that ran when its agent moved, and of which it cannot be proved that
/// nothing reached the tool, ends interrupted with the sentence every other moved turn has:
/// a notice under it, and the same words on its end.
#[test]
fn a_running_turn_ended_by_a_move_says_why_under_it_and_on_its_end() {
    use clarp_kernel::agent_moves::{MOVED, Target};

    let mut world = World::new("moved-running");
    let mut actor = world.open();
    world.send(&mut actor, "u-running", "go", Admission::Queue);
    world.says(1, r#"{"session": "session-1"}"#);
    world.hint(&mut actor);
    let target = Target {
        host: "Destination".into(),
        id: "agent-y".into(),
    };
    let (receipt, out) = actor
        .set_move(Some(target), Some(TurnId(1)), world.tick())
        .unwrap();
    world.carry_out(&mut actor, out);
    assert!(receipt.changed);
    let status = actor.status();
    assert!(
        matches!(status.last.unwrap().outcome, Outcome::Interrupted { reason } if reason == MOVED)
    );
    let rows = actor.tail(20).unwrap().entries;
    let notice = rows
        .iter()
        .find_map(|row| match &row.entry {
            Entry::Notice(notice) if notice.code == "turn-interrupted" => Some(notice.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{:#?}", shown_rows(&rows)));
    assert!(
        notice.text.starts_with("The agent moved to another Host"),
        "{notice:?}"
    );
    let closing: Vec<_> = rows.iter().filter_map(|row| row.turn.clone()).collect();
    assert_eq!(closing.len(), 1, "{:#?}", shown_rows(&rows));
    assert_eq!(closing[0].status, "interrupted");
    assert_eq!(closing[0].reason.as_deref(), Some(notice.text.as_str()));
}

// ---- the turn an artifact names (R102) -------------------------------------------------------

/// The trace of the agent's running turn, as its rows carry it, is what an artifact published in
/// it names: the empty text for a running turn whose message came without one (the Python
/// Host's vectors, `a running turn without a trace`), and none for a turn that does not run:
/// one that ended, an older one, and one parked waiting for an account (the Python Host's PR 470
/// at 1d82795b: parked for its account is not running), until an account takes it up again. A
/// turn that waits a moment for a retry after a dropped connection runs: it names its trace.
#[test]
fn source_trace_a_turn_names_its_trace_only_while_it_runs() {
    let mut world = World::new("source-trace");
    world.profile.accounts = clarp_kernel::recovery::Accounts::Select;
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    assert_eq!(actor.running_trace(1).unwrap(), Some(String::new()));
    assert_eq!(
        actor.running_trace(2).unwrap(),
        None,
        "a turn that is not there"
    );
    world.says(1, "done");
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(actor.running_trace(1).unwrap(), None, "a turn that ended");
    let now = world.tick();
    let traced = Message {
        trace_id: Some("trace-b".to_string()),
        ..message("u-2", "go on")
    };
    let (_, out) = actor.send(&traced, Admission::Queue, now).unwrap();
    world.carry_out(&mut actor, out);
    assert_eq!(actor.running_trace(2).unwrap(), Some("trace-b".to_string()));
    assert_eq!(actor.running_trace(1).unwrap(), None, "an older turn");
    // Turn 2's account is out: it is stopped for it and parks, waiting for an account. Its row
    // stays open, but it does not run: it names nothing.
    world.says(2, r#"{"session": "s2"}"#);
    world.hint(&mut actor);
    let now = world.tick();
    let out = actor.stop_for_an_account(now).unwrap();
    world.carry_out(&mut actor, out);
    world.exits(2, None, Some(15));
    world.hint(&mut actor);
    let waits = actor.waits_for_an_account();
    assert!(
        waits.is_some_and(|(turn, _)| turn == TurnId(2)),
        "{waits:?}"
    );
    assert_eq!(
        actor.running_trace(2).unwrap(),
        None,
        "a turn parked for its account"
    );
    // An account takes it up: its next attempt runs, and it names its trace again.
    let now = world.tick();
    let out = actor.login_changed(now).unwrap();
    world.carry_out(&mut actor, out);
    assert_eq!(actor.running_trace(2).unwrap(), Some("trace-b".to_string()));
    world.says(2, "done");
    world.exits(2, Some(0), None);
    world.hint(&mut actor);
    // Turn 3's connection drops: it waits a moment for its next attempt, the same turn going on,
    // and names its trace in that gap (the release owner's ruling at his merge of PR 470); after
    // the retry it runs again and names it still, with the one token a turn has on this Host.
    let now = world.tick();
    let traced = Message {
        trace_id: Some("trace-c".to_string()),
        ..message("u-3", "and on")
    };
    let (_, out) = actor.send(&traced, Admission::Queue, now).unwrap();
    world.carry_out(&mut actor, out);
    world.says(3, r#"{"session": "s3"}"#);
    world.hint(&mut actor);
    world.write(3, Line::Err("API Error: socket hang up".to_string()));
    world.exits(3, Some(1), None);
    world.hint(&mut actor);
    assert!(actor.retry_at().is_some(), "the turn waits for a retry");
    assert_eq!(actor.waits_for_an_account(), None, "not for an account");
    assert_eq!(
        actor.running_trace(3).unwrap(),
        Some("trace-c".to_string()),
        "a turn that waits for a retry after a dropped connection"
    );
    let out = world.due(&mut actor).expect("the turn is tried again");
    assert!(
        matches!(&out.actions[..], [Action::Launch(order)] if order.turn == TurnId(3) && order.attempt == 2),
        "{:?}",
        out.actions
    );
    world.carry_out(&mut actor, out);
    assert_eq!(
        actor.running_trace(3).unwrap(),
        Some("trace-c".to_string()),
        "the turn retried after a dropped connection"
    );
}

#[test]
fn a_quiet_listener_keeps_its_heartbeat_without_growing_the_principals_ledger() {
    use clarp_actor::bookkeeping::ListenerUpdate;
    use clarp_actor::delegation::{Binding, Transition};
    use clarp_kernel::goals::listener::{Decision, Pending};
    use clarp_ports::log::Kinds;

    let mut world = World::new("quiet-bookkeeping-listener");
    let mut actor = world.open();
    let id = "quiet";
    let caller = "helper";
    let start = world.now_ms;
    assert!(
        actor
            .change_delegation(
                Transition::Start {
                    binding: Binding {
                        delegation_id: id.into(),
                        delegate_agent_id: caller.into()
                    },
                },
                start
            )
            .unwrap()
    );
    let log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let ledger_count = || {
        log.read_after(0, Kinds::only(kind::GOAL_LEDGER), 1000)
            .unwrap()
            .len()
    };
    let mut pending = Pending::default();
    let mut tick = |actor: &mut Actor, now| {
        let progress = actor.applied_bookkeeping(id, 0).unwrap();
        let activity = actor
            .listener_activity(id, caller, &progress, bookkeeping_imported_row)
            .unwrap();
        let mut state = progress.listener;
        assert!(matches!(
            pending.decide(&mut state, id, (0, 0), &activity, "", now),
            Decision::Idle
        ));
        actor
            .keep_listener(
                id,
                0,
                ListenerUpdate {
                    state,
                    applied: (0, 0),
                    since: None,
                    job_handle: "bg1:1:quiet".into(),
                },
                now,
            )
            .unwrap();
    };
    tick(&mut actor, start);
    let before = ledger_count();
    for elapsed in (2000..=60000).step_by(2000) {
        tick(&mut actor, start + elapsed);
    }
    assert_eq!(ledger_count(), before);
    let row = |actor: &Actor| {
        let mut row = json!({});
        actor
            .applied_bookkeeping(id, 0)
            .unwrap()
            .show(&mut row, start + 60000);
        row
    };
    assert_eq!(row(&actor)["last_heartbeat_at"], start + 60000);
    drop(actor);
    let reopened = world.open();
    assert!(row(&reopened)["last_heartbeat_at"].is_null());
    assert_eq!(row(&reopened)["job_handle"], "bg1:1:quiet");
}

// ---- R121: a send whose tool could not be started is tried again, as the Python Host tries it
// (`clarp_kernel::launch_refused`, held to that Host by its vectors), and ends with its sender
// told at the eighth of one refusal.

/// The launch the actor asks for in `out`, where it asks for one.
fn r121_launch(out: &Outputs) -> Option<&ShimOrder> {
    out.actions.iter().find_map(|action| match action {
        Action::Launch(order) => Some(order.as_ref()),
        _ => None,
    })
}

/// The shim of `order` could not start the tool: it says so in its spool, at `t`.
fn r121_no_tool(actor: &mut Actor, order: &ShimOrder, t: i64) -> Outputs {
    let mut spool = SpoolWriter::create(&order.spool).unwrap();
    spool
        .append(&Record {
            t,
            entry: Line::Shim(ShimEvent::SpawnFailed {
                error: "claude: not found".to_string(),
            }),
        })
        .unwrap();
    actor.spool_changed(t).unwrap()
}

/// The launcher could not start the shim of `order`, at `t`.
fn r121_no_shim(actor: &mut Actor, order: &ShimOrder, t: i64) -> Outputs {
    actor
        .launch_failed(order.turn, order.attempt, "clarp-shim: no such file", t)
        .unwrap()
}

/// Every launch the actor asks for is refused by `refuse`, each as its wait ends, until nothing
/// is tried any more: answers which turn was tried when, from `from`. No more than fifty tries.
fn r121_refuse_all(
    world: &mut World,
    actor: &mut Actor,
    mut out: Outputs,
    from: i64,
    refuse: fn(&mut Actor, &ShimOrder, i64) -> Outputs,
) -> Vec<(u64, i64)> {
    let mut tried = Vec::new();
    loop {
        if let Some(order) = r121_launch(&out).cloned() {
            assert!(tried.len() < 50, "tried without end: {tried:?}");
            tried.push((order.turn.0, world.now_ms - from));
            out = refuse(actor, &order, world.now_ms);
            continue;
        }
        let Some(at) = actor.retry_at() else {
            return tried;
        };
        world.now_ms = world.now_ms.max(at);
        out = actor.retry_due(world.now_ms).unwrap();
    }
}

/// What the agent's conversation says of turns that failed.
fn r121_told(actor: &Actor) -> Vec<String> {
    actor
        .tail(100)
        .unwrap()
        .entries
        .into_iter()
        .filter_map(|version| match version.entry {
            Entry::Notice(notice) => Some(notice.text),
            _ => None,
        })
        .collect()
}

fn r121_never_run(error: &str) -> String {
    format!(
        "A message you sent was never run.\n\nThe agent could not be started for it 8 times in a \
         row: {error}. It will not be tried again; send it again once the agent can start."
    )
}

#[test]
fn r121_a_send_refused_every_time_is_tried_as_the_python_host_tries_it_and_its_sender_is_told() {
    let mut world = World::new("r121-refused");
    let mut actor = world.open();
    let sent_at = world.tick();
    let (_, out) = actor
        .send(&message("u-1", "go"), Admission::Queue, sent_at)
        .unwrap();
    // A second send waits behind it.
    let (sent, more) = actor
        .send(&message("u-2", "next"), Admission::Queue, sent_at)
        .unwrap();
    assert!(sent.queued && r121_launch(&more).is_none());
    let tried = r121_refuse_all(&mut world, &mut actor, out, sent_at, r121_no_tool);
    let of = |turn: u64| -> Vec<i64> {
        tried
            .iter()
            .filter(|(t, _)| *t == turn)
            .map(|(_, at)| *at)
            .collect()
    };
    // Its own try, a second, then waits of 1, 2, 4 ... 60 s, and the eighth counted one ends it.
    assert_eq!(
        of(1),
        [
            0, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 124_000
        ]
    );
    // The queued handoff is tried when it is over. R193 counts its first failure and ends at ten.
    assert_eq!(
        of(2),
        [
            124_000, 125_000, 127_000, 131_000, 139_000, 155_000, 187_000, 247_000, 307_000,
            367_000
        ]
    );
    let status = actor.status();
    assert_eq!(status.live, None);
    assert_eq!(
        status.last.unwrap().outcome,
        Outcome::not_started("claude: not found".to_string())
    );
    assert_eq!(
        r121_told(&actor),
        [
            r121_never_run("claude: not found"),
            clarp_kernel::launch_refused::notice(10, "claude: not found"),
        ]
    );
}

#[test]
fn r193_a_queued_handoff_keeps_its_deadline_and_turn_across_restarts() {
    let mut world = World::new("r193-handoff");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "first", Admission::Queue);
    let queued = Message {
        trace_id: Some("handoff-trace".into()),
        ..message("u-2", "second")
    };
    let now = world.tick();
    let (sent, _) = actor.send(&queued, Admission::Queue, now).unwrap();
    assert!(sent.queued);
    world.exits(1, Some(0), None);
    let start = world.tick();
    let out = actor.spool_changed(start).unwrap();
    let mut order = r121_launch(&out).unwrap().clone();
    let schedule = [
        0, 1_000, 3_000, 7_000, 15_000, 31_000, 63_000, 123_000, 183_000, 243_000,
    ];
    for (attempt, elapsed) in schedule.into_iter().enumerate() {
        assert_eq!(order.turn, TurnId(2));
        assert_eq!(order.attempt, u32::try_from(attempt + 1).unwrap());
        let at = start + elapsed;
        world.now_ms = at;
        let out = if attempt % 2 == 0 {
            r121_no_shim(&mut actor, &order, at)
        } else {
            r121_no_tool(&mut actor, &order, at)
        };
        let Some(next) = schedule.get(attempt + 1) else {
            assert_eq!(r121_launch(&out).unwrap().turn, TurnId(3));
            break;
        };
        let due = start + next;
        assert_eq!(actor.retry_at(), Some(due));
        assert!(out.actions.is_empty());
        if attempt == 0 {
            drop(actor);
            actor = world.open();
            let (_, out) = actor
                .send(&message("u-3", "third"), Admission::Queue, world.now_ms)
                .unwrap();
            assert!(
                out.actions.is_empty(),
                "a new send cannot wake the backing-off handoff"
            );
        }
        assert_eq!(actor.retry_at(), Some(due));
        assert!(actor.retry_due(due - 1).unwrap().actions.is_empty());
        let out = actor.retry_due(due).unwrap();
        order = r121_launch(&out).unwrap().clone();
    }
    let failed = actor.status().last.unwrap();
    assert_eq!(failed.id, TurnId(2));
    assert!(failed.never_ran);
    assert_eq!(
        failed.outcome,
        Outcome::not_started("claude: not found".into())
    );
    assert_eq!(
        r121_told(&actor),
        [clarp_kernel::launch_refused::notice(
            10,
            "claude: not found"
        )]
    );
    assert_eq!(
        actor
            .tail(100)
            .unwrap()
            .entries
            .iter()
            .filter(|row| row.entry.id() == "u-2")
            .count(),
        1
    );
    let log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let records = log
        .read_after(0, Kinds::only(kind::AGENT_EVENT), 100)
        .unwrap();
    let started = records.iter().filter(|record| {
        record.turn == Some(2)
            && matches!(
                serde_json::from_slice::<clarp_kernel::agent::AgentEvent>(&record.body).unwrap(),
                clarp_kernel::agent::AgentEvent::Turn {
                    change: clarp_kernel::turn::TurnEvent::Started { .. },
                    ..
                }
            )
    });
    assert_eq!(started.count(), 1, "the handoff's retries reuse its turn");
}

#[test]
fn r136_a_refused_peer_send_is_unrun_only_after_its_last_attempt_and_for_its_sender() {
    let mut world = World::new("r136-request-refused");
    let mut actor = world.open();
    let now = world.tick();
    let id = "u-peer-req-r0123456789ab";
    let requester = "sender";
    let asked = Message {
        origin: Origin::Agent {
            agent_id: requester.into(),
        },
        sender: Some(clarp_kernel::conversation::Sender {
            agent_id: requester.into(),
            ..Default::default()
        }),
        ..message(id, "do this")
    };
    let (_, out) = actor.send(&asked, Admission::Queue, now).unwrap();
    assert_eq!(actor.unrun_request(id, requester).unwrap(), None);
    r121_refuse_all(&mut world, &mut actor, out, now, r121_no_tool);
    drop(actor);

    let actor = world.open();
    let notice = r121_never_run("claude: not found");
    let (_, reason) = notice.split_once("\n\n").unwrap();
    assert_eq!(
        actor.unrun_request(id, requester).unwrap().as_deref(),
        Some(reason)
    );
    assert_eq!(actor.unrun_request(id, "someone-else").unwrap(), None);
}

#[test]
fn r121_a_launcher_that_cannot_start_the_shim_is_tried_the_same_and_its_sender_is_told() {
    let mut world = World::new("r121-no-shim-end");
    let mut actor = world.open();
    let sent_at = world.tick();
    let (_, out) = actor
        .send(&message("u-1", "go"), Admission::Queue, sent_at)
        .unwrap();
    let tried = r121_refuse_all(&mut world, &mut actor, out, sent_at, r121_no_shim);
    let at: Vec<i64> = tried.iter().map(|(_, at)| *at).collect();
    assert_eq!(
        at,
        [
            0, 1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 124_000
        ]
    );
    assert_eq!(
        r121_told(&actor),
        [r121_never_run("clarp-shim: no such file")]
    );
}

#[test]
fn r121_a_refused_turn_is_the_agents_turn_a_users_send_asks_for_it_again_and_a_stop_ends_it() {
    let mut world = World::new("r121-behind");
    let mut actor = world.open();
    let now = world.tick();
    let (_, out) = actor
        .send(&message("u-1", "first"), Admission::Queue, now)
        .unwrap();
    let order = r121_launch(&out).cloned().unwrap();
    r121_no_tool(&mut actor, &order, now);
    // Refused at its own try: it waits a second, and holds the agent; refused again, counted.
    assert_eq!(actor.retry_at(), Some(now + 1_000));
    let out = actor.retry_due(now + 1_000).unwrap();
    let second = r121_launch(&out).cloned().unwrap();
    r121_no_tool(&mut actor, &second, now + 1_000);
    assert_eq!(actor.retry_at(), Some(now + 2_000));
    // A user's send in the meantime waits behind it, and asks for the agent again: the first is
    // tried at once, and its count begins anew.
    let later = now + 1_400;
    let (sent, out) = actor
        .send(&message("u-2", "second"), Admission::Queue, later)
        .unwrap();
    assert!(sent.queued, "nothing overtakes the turn that waits");
    let again = r121_launch(&out)
        .cloned()
        .expect("the first is tried at once");
    assert_eq!((again.turn, again.attempt), (TurnId(1), 3));
    r121_no_tool(&mut actor, &again, later);
    assert_eq!(
        actor.retry_at(),
        Some(later + 1_000),
        "the first refusal of a count begun anew waits a second"
    );
    assert_eq!(actor.status().waiting, [TurnId(2)]);
    // The user's Stop ends the wait at once; nothing is tried again.
    let stop_at = later + 500;
    let (_, out) = actor.stop("user", stop_at).unwrap();
    assert!(r121_launch(&out).is_none());
    assert!(matches!(
        actor.status().last.unwrap().outcome,
        Outcome::Stopped { .. }
    ));
    assert_eq!(actor.retry_at(), None);
}

#[test]
fn r121_a_restart_in_the_middle_keeps_the_turn_and_counts_from_nothing() {
    let mut world = World::new("r121-restart");
    let mut actor = world.open();
    let now = world.tick();
    let (_, out) = actor
        .send(&message("u-1", "go"), Admission::Queue, now)
        .unwrap();
    let order = r121_launch(&out).cloned().unwrap();
    r121_no_shim(&mut actor, &order, now);
    let out = actor.retry_due(now + 1_000).unwrap();
    let second = r121_launch(&out).cloned().unwrap();
    r121_no_shim(&mut actor, &second, now + 1_000);
    let out = actor.retry_due(now + 2_000).unwrap();
    let third = r121_launch(&out).cloned().unwrap();
    r121_no_shim(&mut actor, &third, now + 2_000);
    assert_eq!(
        actor.retry_at(),
        Some(now + 4_000),
        "the second counted one: two seconds"
    );

    // The Host starts again while the turn waits: the turn is still the agent's, tried at once,
    // and counted from nothing, as the Python Host's queue tries it when it starts.
    drop(actor);
    world.now_ms = now + 3_000;
    let mut actor = world.open();
    let reopened = world.now_ms;
    assert!(actor.retry_at().is_some_and(|at| at <= reopened));
    let out = actor.retry_due(reopened).unwrap();
    let fourth = r121_launch(&out).cloned().unwrap();
    assert_eq!((fourth.turn, fourth.attempt), (TurnId(1), 4));
    r121_no_shim(&mut actor, &fourth, reopened);
    assert_eq!(actor.retry_at(), Some(reopened + 1_000));
}

/// A turn whose launch was refused waits for a retry, not for an account (R121): it is the same
/// turn going on in a moment, so it names its trace while it waits, as a turn between two
/// attempts after a dropped connection does; and none once its refusals end it.
#[test]
fn r121_a_turn_that_waits_on_a_refused_launch_names_its_trace() {
    let mut world = World::new("r121-trace");
    let mut actor = world.open();
    let sent_at = world.tick();
    let traced = Message {
        trace_id: Some("trace-r".to_string()),
        ..message("u-1", "go")
    };
    let (_, out) = actor.send(&traced, Admission::Queue, sent_at).unwrap();
    let order = r121_launch(&out).cloned().unwrap();
    assert_eq!(actor.running_trace(1).unwrap(), Some("trace-r".to_string()));
    // The shim could not start the tool: the turn waits a second for its next try.
    r121_no_tool(&mut actor, &order, sent_at);
    assert_eq!(actor.retry_at(), Some(sent_at + 1_000));
    assert_eq!(actor.waits_for_an_account(), None, "not for an account");
    assert_eq!(
        actor.running_trace(1).unwrap(),
        Some("trace-r".to_string()),
        "a turn that waits on a refused launch of the tool"
    );
    // The launcher could not start the shim of the next try: the same.
    world.now_ms = sent_at + 1_000;
    let out = actor.retry_due(world.now_ms).unwrap();
    let second = r121_launch(&out).cloned().unwrap();
    assert_eq!((second.turn, second.attempt), (TurnId(1), 2));
    r121_no_shim(&mut actor, &second, world.now_ms);
    assert!(actor.retry_at().is_some());
    assert_eq!(
        actor.running_trace(1).unwrap(),
        Some("trace-r".to_string()),
        "a turn that waits on a refused launch of the shim"
    );
    // Refused until its count ends it, at the eighth refusal of the tool in a row (the shim's
    // was another refusal): it runs no more, and names no trace.
    let tried = r121_refuse_all(
        &mut world,
        &mut actor,
        Outputs::default(),
        sent_at,
        r121_no_tool,
    );
    assert_eq!(tried.len(), 8, "{tried:?}");
    assert_eq!(actor.status().live, None);
    assert_eq!(actor.running_trace(1).unwrap(), None);
}

/// A message another agent sent, under a trace its caller named.
fn from_an_agent(id: &str, trace: &str) -> (Message, Marks) {
    let message = Message {
        trace_id: Some(trace.to_string()),
        origin: Origin::Agent {
            agent_id: "a-boss".to_string(),
        },
        sender: Some(clarp_kernel::conversation::Sender {
            agent_id: "a-boss".to_string(),
            name: "Boss".to_string(),
            session: "boss".to_string(),
        }),
        ..message(id, "from an agent")
    };
    let marks = Marks {
        coordination: Some("a-boss".to_string()),
        trace_named: true,
        user_word: false,
        wait_for_turn: false,
    };
    (message, marks)
}

#[test]
fn a_verified_relay_is_mixed_at_acceptance_with_its_sender() {
    let mut world = World::new("relay-mixed");
    let mut actor = world.open();
    let (message, mut marks) = from_an_agent("u-relay", "tr-relay");
    marks.user_word = true;
    let (sent, _) = actor
        .send_marked(&message, Admission::Later, None, &marks, world.tick())
        .unwrap()
        .unwrap();
    assert_eq!(sent.turn, Some(TurnId(1)));
    let log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let mixed = log
        .find(&clarp_kernel::journal::mixed_coordination_key(1))
        .unwrap()
        .unwrap();
    assert_eq!((mixed.kind, mixed.turn), (kind::MIXED_TURN, Some(1)));
    assert!(
        log.find(&clarp_kernel::journal::coordination_key(1))
            .unwrap()
            .is_some()
    );
    assert!(actor.mark(1).unwrap().is_none());
    let page = actor.tail_of(4, Which::WithoutCoordination).unwrap();
    let Entry::Message(relay) = &page.entries[0].entry else {
        panic!("expected the accepted relay");
    };
    assert_eq!(relay.origin, message.origin);
    assert_eq!(relay.sender, message.sender);
}

#[test]
fn a_verified_relay_with_a_new_id_reveals_the_prior_turn_of_its_trace() {
    let mut world = World::new("relay-trace-mixed");
    let mut actor = world.open();
    let (first, ordinary) = from_an_agent("u-first", "tr-relay");
    actor
        .send_marked(&first, Admission::Queue, None, &ordinary, world.tick())
        .unwrap()
        .unwrap();
    let before = actor.tail_of(4, Which::WithoutCoordination).unwrap();
    assert!(before.entries.is_empty());

    let verified = Marks {
        user_word: true,
        ..ordinary.clone()
    };
    let (sent, out) = actor
        .send_marked(&first, Admission::Queue, None, &verified, world.tick())
        .unwrap()
        .unwrap();
    assert!(sent.duplicate);
    assert!(!out.changed.conversation);
    assert_eq!(actor.head_revision(), before.latest_revision);
    assert_eq!(actor.mark(1).unwrap().as_deref(), Some("a-boss"));

    let (relay, _) = from_an_agent("u-relay", "tr-relay");
    assert!(
        actor
            .send_marked(&relay, Admission::Later, None, &ordinary, world.tick())
            .unwrap()
            .is_err()
    );
    let (sent, out) = actor
        .send_marked(&relay, Admission::Later, None, &verified, world.tick())
        .unwrap()
        .unwrap();
    assert_eq!(sent.turn, Some(TurnId(2)));
    assert!(out.changed.conversation);
    let page = actor
        .after_of(before.latest_revision, 4, Which::WithoutCoordination)
        .unwrap();
    assert_eq!(page.entries.len(), 1);
    assert_eq!(page.entries[0].entry.id(), "u-first");
    assert!(page.entries[0].coordination.is_none());
    assert!(actor.mark(2).unwrap().is_none());

    let (again, out) = actor
        .send_marked(&relay, Admission::Later, None, &verified, world.tick())
        .unwrap()
        .unwrap();
    assert!(again.duplicate && !out.changed.conversation);
    assert_eq!(actor.head_revision(), page.latest_revision);
}

#[test]
fn a_turn_accepted_without_a_note_capability_stays_visible_when_that_capability_returns() {
    let mut world = World::new("coordination-without-notes");
    let mut actor = world.open();
    actor.hide_coordination(false);
    let (message, marks) = from_an_agent("u-without-notes", "tr-without-notes");
    let now = world.tick();
    let (sent, _) = actor
        .send_marked(&message, Admission::Queue, None, &marks, now)
        .unwrap()
        .unwrap();
    assert_eq!(sent.turn, Some(TurnId(1)));
    actor.hide_coordination(true);

    let page = actor.tail_of(4, Which::WithoutCoordination).unwrap();
    assert!(
        page.entries
            .iter()
            .any(|row| row.entry.id() == "u-without-notes")
    );
    assert!(page.hidden_before.is_empty());
    assert!(page.hidden_after.is_none());
}

#[test]
fn a_turn_that_answers_another_agent_is_marked_in_its_acceptance_and_its_notes_are_counted_into_its_end()
 {
    let mut world = World::new("coordination");
    let mut actor = world.open();
    let (asked, marks) = from_an_agent("u-a1", "tr-1");
    let now = world.tick();
    let (sent, out) = actor
        .send_marked(&asked, Admission::Queue, None, &marks, now)
        .unwrap()
        .unwrap();
    assert_eq!(sent.turn, Some(TurnId(1)));
    world.carry_out(&mut actor, out);
    // The mark is the acceptance's, found by its key: one item, written with the turn.
    assert_eq!(actor.mark(1).unwrap().as_deref(), Some("a-boss"));
    // What the log holds under a key, as the agent's own log finds it.
    let found = |world: &World, key: &str| {
        let log = world
            .engine
            .open(&world.profile.dir, standard_set("zstd").unwrap())
            .unwrap();
        log.find(key).unwrap().map(|item| (item.kind, item.turn))
    };
    assert_eq!(
        found(&world, "coordination-1"),
        Some((kind::AGENT_EVENT, Some(1))),
        "the acceptance of a marked turn has its key"
    );

    // A note from the running turn: a row of its own in the turn's trace.
    let now = world.tick();
    let (noted, out) = actor.leave_note(1, "note-a1-green", "Green.", now).unwrap();
    assert_eq!(
        noted,
        Noted::Written {
            id: "note-a1-green".to_string(),
            trace_id: "tr-1".to_string()
        }
    );
    assert!(out.changed.conversation);
    // The same note again is the same note; the same id with other words is refused; a turn
    // that is not the running one leaves none.
    let now = world.tick();
    let (again, out) = actor.leave_note(1, "note-a1-green", "Green.", now).unwrap();
    assert_eq!(
        again,
        Noted::Again {
            id: "note-a1-green".to_string(),
            trace_id: "tr-1".to_string()
        }
    );
    assert!(!out.changed.conversation);
    let (other, _) = actor.leave_note(1, "note-a1-green", "Red.", now).unwrap();
    assert_eq!(other, Noted::OtherWords);
    let (elsewhere, _) = actor.leave_note(2, "note-a1-blue", "Blue.", now).unwrap();
    assert_eq!(elsewhere, Noted::NotRunning);
    let (second, _) = actor.leave_note(1, "note-a1-blue", "Blue.", now).unwrap();
    assert!(matches!(second, Noted::Written { .. }));

    // A send that names the trace another message has is refused; the same message again is
    // the same message; a trace the Host minted is not asked about.
    let now = world.tick();
    let theirs = Message {
        trace_id: Some("tr-1".to_string()),
        ..message("u-mine", "mine")
    };
    let named = Marks {
        trace_named: true,
        ..Marks::default()
    };
    assert_eq!(
        actor
            .send_marked(&theirs, Admission::Queue, None, &named, now)
            .unwrap()
            .unwrap_err(),
        TraceTaken
    );
    let posing = Message {
        origin: Origin::User,
        ..asked.clone()
    };
    assert_eq!(
        actor
            .send_marked(&posing, Admission::Queue, None, &named, now)
            .unwrap()
            .unwrap_err(),
        TraceTaken,
        "the same id with another origin is another message"
    );
    // The same id and origin from another sender: another message too, no retry.
    let another = Message {
        sender: Some(clarp_kernel::conversation::Sender {
            agent_id: "a-other".to_string(),
            name: "Other".to_string(),
            session: "other".to_string(),
        }),
        origin: Origin::Agent {
            agent_id: "a-other".to_string(),
        },
        ..asked.clone()
    };
    assert_eq!(
        actor
            .send_marked(&another, Admission::Queue, None, &named, now)
            .unwrap()
            .unwrap_err(),
        TraceTaken,
        "the same id and origin from another sender is another message"
    );
    let (retried, _) = actor
        .send_marked(&asked, Admission::Queue, None, &marks, now)
        .unwrap()
        .unwrap();
    assert!(retried.duplicate);
    assert!(TRACE_TAKEN.starts_with("trace_id already belongs to another message"));

    // A restart in the middle of the turn loses neither the mark nor the count.
    drop(actor);
    let mut actor = world.open();
    assert_eq!(actor.mark(1).unwrap().as_deref(), Some("a-boss"));
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    let page = actor.tail(100).unwrap();
    let rows: Vec<_> = page
        .entries
        .iter()
        .map(|row| (row.entry.id(), row.coordination.as_deref()))
        .collect();
    // The prompt belongs to the agents. Notes address the user even in a marked turn.
    assert_eq!(
        rows,
        [
            ("u-a1", Some("a-boss")),
            ("note-a1-green", None),
            ("note-a1-blue", None),
        ]
    );
    for which in [
        Which::WithoutCoordination,
        Which::chat(true).conversation_view(true),
    ] {
        let shown = actor.tail_of(100, which).unwrap();
        let ids: Vec<_> = shown.entries.iter().map(|row| row.entry.id()).collect();
        assert_eq!(ids, ["note-a1-green", "note-a1-blue"]);
    }
    let end = page
        .entries
        .iter()
        .find_map(|row| row.turn.clone())
        .expect("the turn ended");
    assert_eq!(end.note_count, 2);

    // The user's turn after it is not marked, and its end counts no note.
    world.send(&mut actor, "u-2", "and you?", Admission::Queue);
    assert_eq!(actor.mark(2).unwrap(), None);
    world.exits(2, Some(0), None);
    world.hint(&mut actor);
    let page = actor.tail(100).unwrap();
    let mine = page
        .entries
        .iter()
        .find(|row| row.entry.id() == "u-2")
        .unwrap();
    assert_eq!(mine.coordination, None);
    assert_eq!(mine.turn.as_ref().map(|end| end.note_count), Some(0));
    assert_eq!(
        found(&world, "coordination-2"),
        None,
        "an unmarked turn's acceptance has no key"
    );
    assert_eq!(
        found(&world, "trace-tr-1").map(|(kind, _)| kind),
        Some(kind::TRACE)
    );
    // A trusted Host trace follows the ordinary admission path even if the supplied ID
    // already exists. The original caller-named trace keeps its owner.
    let now = world.tick();
    let (trusted, _) = actor
        .send_marked(&theirs, Admission::Queue, None, &Marks::default(), now)
        .unwrap()
        .unwrap();
    assert!(!trusted.duplicate);
    let (again, _) = actor
        .send_marked(&asked, Admission::Queue, None, &marks, now)
        .unwrap()
        .unwrap();
    assert!(again.duplicate);
}

/// Fills an agent's log with `turns` turns that are over, as a long conversation's log holds them:
/// each its acceptance, its message, its reply, how it ended (a part of the reply's row) and its
/// settling; another agent's mark on every 87th turn and on the newest `marked_newest`. Written
/// straight into the log in large appends: the shape the actor reads, without running a turn.
fn fill(world: &World, turns: u64, marked_newest: u64) {
    use clarp_kernel::agent::AgentEvent;
    use clarp_kernel::conversation::{Reply, TurnEnd};
    use clarp_kernel::journal::coordination_key;
    use clarp_kernel::turn::TurnEvent;
    use clarp_ports::log::NewItem;
    let mut log = world
        .engine
        .open(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let mut items = Vec::new();
    for turn in 1..=turns {
        let marked = turn % 87 == 0 || turn + marked_newest > turns;
        let origin = if marked {
            Origin::Agent {
                agent_id: "a-boss".to_string(),
            }
        } else {
            Origin::User
        };
        let at = 1_000 + i64::try_from(turn).unwrap();
        let message_seq = (turn - 1) * 5 + 2;
        let event = |change: TurnEvent| {
            serde_json::to_vec(&AgentEvent::Turn {
                turn: TurnId(turn),
                change,
            })
            .unwrap()
        };
        let accepted = TurnEvent::Accepted {
            turn: TurnId(turn),
            message_seq,
            origin: origin.clone(),
            admission: Admission::Queue,
            at_ms: at,
            coordination: marked.then(|| "a-boss".to_string()),
            user_word: None,
        };
        let mut item = NewItem::new(kind::AGENT_EVENT, at, event(accepted)).in_turn(turn);
        if marked {
            item.key = Some(coordination_key(turn));
        }
        items.push(item);
        let trace = Some(format!("tp{turn}"));
        let said = Entry::Message(Message {
            trace_id: trace.clone(),
            origin: origin.clone(),
            ..message(&format!("u-p{turn}"), &format!("message {turn}"))
        });
        items.push(said.to_item(at).unwrap().in_turn(turn));
        let reply = Entry::Reply(Reply {
            id: format!("r-p{turn}"),
            turn,
            text: format!("reply {turn}"),
            trace_id: trace.clone(),
            origin,
            tools: Vec::new(),
            backend_session: None,
        });
        items.push(reply.to_item(at).unwrap());
        let end = Entry::TurnEnd(TurnEnd {
            id: format!("t-{turn}"),
            turn,
            closes: format!("r-p{turn}"),
            status: "completed".to_string(),
            never_ran: None,
            replaced_by: None,
            started_at_ms: Some(at),
            ended_at_ms: at,
            tool_count: 0,
            trace_id: trace,
            model: None,
            tokens_in: None,
            tokens_out: None,
            context_tokens: None,
            cost_micros: None,
            provider_usage: Vec::new(),
            cost_so_far: None,
            total: None,
            limits: None,
            note_count: 0,
            reason: None,
            kind: None,
        });
        items.push(end.to_item(at).unwrap());
        let settled = TurnEvent::Settled {
            outcome: Outcome::Withdrawn {
                by: "filled".to_string(),
            },
            at_ms: at,
        };
        items.push(NewItem::new(kind::AGENT_EVENT, at, event(settled)).in_turn(turn));
        if items.len() >= 10_000 {
            log.append(&items).unwrap();
            items.clear();
        }
    }
    if !items.is_empty() {
        log.append(&items).unwrap();
    }
}

/// One of the two SQLite conversations sampled by the coordination benchmark.
struct CostFixture {
    // Close the SQLite actor before the world removes its scratch directory.
    actor: Actor,
    world: World,
    turns: u64,
    middle: String,
}

impl CostFixture {
    fn new(rows: u64) -> Self {
        let mut world = World::new(&format!("costs-{rows}"));
        world.engine = Box::new(clarp_store_sqlite::SqliteEngine::new());
        let turns = rows / 2;
        fill(&world, turns, 2_500.min(turns / 2));
        let actor = world.open();
        let middle = format!("u-p{}", turns / 2);
        Self {
            actor,
            world,
            turns,
            middle,
        }
    }
}

/// Sample both sizes in each round, alternating the order so they see the same
/// stretch of runner load. Return the median microseconds for each size.
fn paired_medians<const N: usize>(
    fixtures: &mut [CostFixture; 2],
    mut work: impl FnMut(&mut CostFixture, usize),
) -> [u128; 2] {
    let mut samples = [[0; N]; 2];
    let [small, big] = &mut samples;
    for (round, (small, big)) in small.iter_mut().zip(big.iter_mut()).enumerate() {
        let mut pair = [(0, small), (1, big)];
        pair.rotate_left(round % 2);
        for (size, sample) in pair {
            let began = std::time::Instant::now();
            work(&mut fixtures[size], round);
            *sample = began.elapsed().as_micros();
        }
    }
    samples.map(|mut times| {
        times.sort_unstable();
        times[N / 2]
    })
}

#[test]
fn coordination_costs_the_same_in_a_conversation_of_300_000_rows_as_in_one_of_3_000() {
    const READS: usize = 31;
    const SENDS_AND_NOTES: usize = 15;
    const SETTLES: usize = 9;
    let mut fixtures = [CostFixture::new(3_000), CostFixture::new(300_000)];
    let tail_marked = paired_medians::<READS>(&mut fixtures, |fixture, _| {
        let page = fixture.actor.tail(100).unwrap();
        assert!(page.entries.iter().all(|row| row.coordination.is_some()));
    });
    let before_unmarked = paired_medians::<READS>(&mut fixtures, |fixture, _| {
        let page = fixture.actor.before(&fixture.middle, 100).unwrap().unwrap();
        assert_eq!(page.entries.len(), 100);
    });
    let send = paired_medians::<SENDS_AND_NOTES>(&mut fixtures, |fixture, at| {
        let (asked, marks) = from_an_agent(&format!("u-s{at}"), &format!("ts{at}"));
        let now = fixture.world.tick();
        let (sent, out) = fixture
            .actor
            .send_marked(&asked, Admission::Queue, None, &marks, now)
            .unwrap()
            .unwrap();
        assert!(!sent.duplicate);
        fixture.world.carry_out(&mut fixture.actor, out);
    });
    let note = paired_medians::<SENDS_AND_NOTES>(&mut fixtures, |fixture, at| {
        let now = fixture.world.tick();
        let (noted, _) = fixture
            .actor
            .leave_note(fixture.turns + 1, &format!("note-a1-n{at}"), "Noted.", now)
            .unwrap();
        assert!(matches!(noted, Noted::Written { .. }));
    });
    let settle = paired_medians::<SETTLES>(&mut fixtures, |fixture, at| {
        let turn = fixture.turns + 1 + u64::try_from(at).unwrap();
        fixture.world.exits(turn, Some(0), None);
        fixture.world.hint(&mut fixture.actor);
    });
    for fixture in &mut fixtures {
        let end = fixture
            .actor
            .tail(200)
            .unwrap()
            .entries
            .into_iter()
            .find(|row| row.entry.id() == "u-s0")
            .and_then(|row| row.turn)
            .expect("the first send's turn ended");
        assert_eq!(end.note_count, u32::try_from(SENDS_AND_NOTES).unwrap());
    }
    let measurements = [
        ("a page of marked rows", READS, tail_marked),
        ("a page of unmarked rows", READS, before_unmarked),
        ("a send's acceptance", SENDS_AND_NOTES, send),
        ("a note", SENDS_AND_NOTES, note),
        ("a turn's end", SETTLES, settle),
    ];
    let mut said =
        String::from("coordination costs, interleaved median us, 3,000 -> 300,000 rows:\n");
    for (what, samples, [small, big]) in measurements {
        use std::fmt::Write as _;
        writeln!(
            said,
            "  {what} ({samples} samples per size): {small} -> {big}"
        )
        .unwrap();
    }
    // Written past the test harness's capture, so that a passing run shows the numbers too.
    std::io::Write::write_all(&mut std::io::stderr(), said.as_bytes()).unwrap();
    // Keep the original scaling bound, including its allowance for millisecond noise.
    let bound = |small: u128| (small * 2).max(small + 1_000);
    for (what, _, [small, big]) in measurements {
        assert!(
            big <= bound(small),
            "{what}: {small} us -> {big} us\n{said}"
        );
    }
    assert!(
        tail_marked[1] <= bound(before_unmarked[1]),
        "marked {} us, unmarked {} us",
        tail_marked[1],
        before_unmarked[1]
    );
}

#[test]
fn every_row_says_which_session_of_the_tool_it_came_from() {
    let mut world = World::new("row-sessions");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.says(
        1,
        r#"{"type":"system","subtype":"init","session_id":"tool-session-1"}"#,
    );
    claude_message(&mut world, 1, "a", "Done.", &[]);
    world.says(
        1,
        r#"{"type":"result","subtype":"success","is_error":false,"result":"Done."}"#,
    );
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    let page = actor.tail(10).unwrap();
    let sessions: Vec<(String, Option<String>)> = page
        .entries
        .iter()
        .map(|row| (row.entry.id().to_string(), row.session.clone()))
        .collect();
    assert_eq!(
        sessions,
        [
            ("u-1".to_string(), Some("tool-session-1".to_string())),
            ("r-a".to_string(), Some("tool-session-1".to_string())),
        ]
    );
    let Entry::Reply(reply) = &page.entries[1].entry else {
        panic!("the second row is the reply: {:?}", page.entries[1]);
    };
    assert_eq!(reply.backend_session.as_deref(), Some("tool-session-1"));
}

/// The owner, on 23 Nov 2026, of an agent that answered his waiting messages one turn at a
/// time: the user's messages that waited behind a turn are one turn, with all of them in its
/// prompt, and every attempt of it is given all of them, also after a restart.
#[test]
fn the_users_waiting_messages_are_one_turn_and_its_retry_is_given_all_of_them() {
    let mut world = World::new("together");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    for (id, text) in [
        ("u-2", "first words"),
        ("u-3", "second words"),
        ("u-4", "third words"),
    ] {
        world.send(&mut actor, id, text, Admission::Queue);
    }
    let waiting: Vec<(String, bool)> = actor
        .queue()
        .unwrap()
        .into_iter()
        .map(|waiting| (waiting.message_id, waiting.read_together))
        .collect();
    assert_eq!(
        waiting,
        ["u-2", "u-3", "u-4"].map(|id| (id.to_string(), true)),
        "the tool that runs cannot take them: they wait to be read together"
    );

    world.says(1, "One.");
    world.exits(1, Some(0), None);
    let out = world.hint(&mut actor);
    assert_eq!(world.took, vec![1, 2], "one turn for the three");
    let together = clarp_kernel::told::together(&["first words", "second words", "third words"]);
    assert!(world.prompts[1].contains(&together), "{:?}", world.prompts);
    let read: Vec<u64> = out.joined_reads.iter().map(|read| read.turn.0).collect();
    assert_eq!(read, vec![3, 4], "the queue tells each started");
    assert!(actor.queue().unwrap().is_empty());
    let said = |actor: &Actor| -> Vec<(String, String)> {
        shown(actor)
            .into_iter()
            .filter(|(_, says)| says.starts_with("user: ") || says.starts_with("agent: "))
            .collect()
    };
    assert_eq!(
        said(&actor),
        vec![
            pair("u-1", "user: go"),
            pair("r-1-1", "agent: One."),
            pair("u-2", "user: first words"),
            pair("u-3", "user: second words"),
            pair("u-4", "user: third words"),
        ],
        "each is a row of its own, in order"
    );

    // The connection drops before the tool did anything: the turn waits for its next attempt,
    // and the Host is started again meanwhile.
    world.write(2, Line::Err("API Error: socket hang up".to_string()));
    world.exits(2, Some(1), None);
    world.hint(&mut actor);
    assert!(
        actor.retry_at().is_some(),
        "the turn waits for its next attempt"
    );
    drop(actor);
    let mut actor = world.open();
    let out = world.due(&mut actor).expect("the turn is tried again");
    assert!(
        matches!(&out.actions[..], [Action::Launch(order)] if order.turn == TurnId(2) && order.attempt == 2),
        "{:?}",
        out.actions
    );
    world.carry_out(&mut actor, out);
    assert_eq!(world.took, vec![1, 2, 2]);
    assert!(
        world.prompts[2].contains(&together),
        "the next attempt is given all three, not the first alone: {:?}",
        world.prompts
    );

    world.says(2, "All three.");
    world.exits(2, Some(0), None);
    world.hint(&mut actor);
    let rows = said(&actor);
    assert_eq!(rows.len(), 6, "{rows:?}");
    assert_eq!(
        rows[5].1, "agent: All three.",
        "one answer, after the three"
    );
    let (asked, answer) = actor
        .last_finished_for(|by| by == "user", 0)
        .unwrap()
        .expect("what the agent last finished for its user is the turn the three went into");
    assert_eq!(
        (asked.entry.id(), answer.entry.id()),
        ("u-4", rows[5].0.as_str())
    );
    assert!(actor.queue().unwrap().is_empty());
    assert_eq!(actor.status().waiting, vec![]);
}

#[test]
fn one_same_call_prompt_survives_a_failed_launch_and_host_restart() {
    let mut world = World::new("call-together-unissued");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "occupy the agent", Admission::Queue);
    for (id, text) in [("u-2", "first utterance"), ("u-3", "second utterance")] {
        let said = Message {
            voice_call: Some("fixture-call".into()),
            call: Some("In a call with the owner".into()),
            ..message(id, text)
        };
        let (sent, out) = actor.send(&said, Admission::Queue, world.tick()).unwrap();
        assert!(sent.queued);
        world.carry_out(&mut actor, out);
    }
    world.says(1, "The previous turn answered.");
    world.exits(1, Some(0), None);
    let out = actor.spool_changed(world.tick()).unwrap();
    let order = r121_launch(&out).expect("one launch for the waiting call words");
    assert_eq!((order.turn, order.attempt), (TurnId(2), 1));
    assert!(!order.spool.exists());
    assert_eq!(world.took, [1]);

    // No shim was started, so the ordinary launch refusal parks these words for retry.
    let refused = r121_no_shim(&mut actor, order, world.tick());
    assert!(r121_launch(&refused).is_none());
    assert!(actor.retry_at().is_some());
    drop(actor);
    let mut actor = world.open();
    assert_eq!(world.took, [1], "the unissued launch has no receipt");
    let out = world.due(&mut actor).expect("the same call turn is due");
    let order = r121_launch(&out).expect("the retry kept the call turn");
    assert_eq!((order.turn, order.attempt), (TurnId(2), 2));
    world.carry_out(&mut actor, out);
    let together = clarp_kernel::told::together(&["first utterance", "second utterance"]);
    assert_eq!(world.took, [1, 2]);
    assert_eq!(world.prompts.len(), 2);
    assert!(world.prompts[1].contains(&together));

    world.says(2, "The call turn answered both.");
    world.exits(2, Some(0), None);
    world.hint(&mut actor);
    let rows = shown(&actor);
    for id in ["u-2", "u-3"] {
        assert_eq!(rows.iter().filter(|(row, _)| row == id).count(), 1, "{id}");
    }
    assert!(actor.queue().unwrap().is_empty());
    assert_eq!(world.took, [1, 2]);
}

/// Android's CL-042 (issues 858 and 859): two of the user's messages wait behind a turn, and the
/// next turn takes the second with its own at its start. While that turn runs, the live turn and
/// a chat read agree on both: the message read with its own is in `read_rows` from the turn's
/// start, read at the start (`read_rows_at`), as its row's `read_into.at` says; and words of the
/// turn that nothing has decided yet are no answer in either until the turn decides.
#[test]
fn a_message_read_at_a_turns_start_is_told_so_live_and_in_the_chat_and_undecided_words_are_no_answer()
 {
    let mut world = World::new("together-read-at-start");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.send(&mut actor, "u-2", "first words", Admission::Queue);
    world.send(&mut actor, "u-3", "second words", Admission::Queue);
    world.says(1, "One.");
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(world.took, vec![1, 2], "one turn for the two");

    let chat = |actor: &Actor| actor.tail_of(100, Which::chat(true)).unwrap().entries;
    let row = |rows: &[Versioned], id: &str| {
        rows.iter()
            .find(|row| row.entry.id() == id)
            .cloned()
            .unwrap_or_else(|| panic!("{id} is a row: {:?}", shown_rows(rows)))
    };
    let live = actor.shown_whole(world.tick());
    assert_eq!(live["turn"]["read_rows"], json!(["u-3"]), "{live}");
    assert_eq!(live["turn"]["read_rows_at"], json!(["start"]), "{live}");
    let rows = chat(&actor);
    assert_eq!(row(&rows, "u-2").read_into, None, "the turn's own message");
    let read = row(&rows, "u-3")
        .read_into
        .expect("read into the turn of u-2");
    assert_eq!((read.turn, read.at), (2, ReadAt::Start));

    // It says a word before it works. Nothing has decided it yet: the chat says commentary, as
    // the live turn does (issue 771; the scripted tool's whole replies show no live item, so the
    // hub's own tests hold that side).
    world.says(2, r#"{"reply": "OK"}"#);
    world.hint(&mut actor);
    let interim = row(&chat(&actor), "r-2-1");
    assert!(
        interim.commentary && !interim.live,
        "undecided words are no answer in the chat: {interim:?}"
    );
    world.says(
        2,
        r#"{"tool": "Bash", "id": "t1", "input": {"command": "ls"}}"#,
    );
    world.says(2, r#"{"done": "t1", "output": "a.txt"}"#);
    world.says(2, r#"{"reply": "Both done."}"#);
    world.hint(&mut actor);
    let rows = chat(&actor);
    assert!(row(&rows, "r-2-1").commentary, "work came after it");
    let answer = row(&rows, "r-2-2");
    assert!(
        answer.commentary,
        "not decided while the turn runs: {answer:?}"
    );
    let undecided = answer.revision;
    let live = actor.shown_whole(world.tick());
    assert_eq!(
        live["turn"]["read_rows"],
        json!(["u-3"]),
        "told once: {live}"
    );

    world.exits(2, Some(0), None);
    world.hint(&mut actor);
    let rows = chat(&actor);
    assert!(
        row(&rows, "r-2-1").commentary,
        "said along the way, for good"
    );
    let answer = row(&rows, "r-2-2");
    assert!(
        !answer.commentary,
        "the turn's end decides its last words: {answer:?}"
    );
    assert!(
        answer.revision > undecided,
        "a reader that holds the undecided row is given the answer again"
    );
    let read = row(&rows, "u-3").read_into.expect("still read into turn 2");
    assert_eq!(read.at, ReadAt::Start);
}

/// Turn 1 runs, and the user's three messages wait behind it: turn 2 takes the two behind
/// its own.
fn three_waiting(name: &str) -> (World, Actor) {
    let mut world = World::new(name);
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    for (id, text) in [
        ("u-2", "first words"),
        ("u-3", "second words"),
        ("u-4", "third words"),
    ] {
        world.send(&mut actor, id, text, Admission::Queue);
    }
    world.says(1, "One.");
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(world.took, vec![1, 2]);
    assert!(actor.queue().unwrap().is_empty());
    (world, actor)
}

fn user_rows(actor: &Actor) -> Vec<String> {
    shown(actor)
        .into_iter()
        .filter(|(_, says)| says.starts_with("user: "))
        .map(|(id, _)| id)
        .collect()
}

/// Maximus's ruling of 23 Nov 2026: nothing the user wrote ends unanswered because someone
/// else stopped the turn. An agent's Stop of a turn that had not begun its answer gives the
/// user's messages it took back to the queue, in order; they keep their rows, and the turn
/// that takes them again writes none. The user's own Stop ends them with the turn.
#[test]
fn an_agents_stop_gives_the_users_messages_back_and_the_users_stop_ends_them() {
    let (mut world, mut actor) = three_waiting("together-agent-stop");
    let agent = clarp_kernel::control::Control {
        actor: "agent:hazel".to_string(),
        verified: true,
        reason: "not now".to_string(),
    };
    let (_, out) = actor.stop_as(agent, world.tick()).unwrap();
    world.carry_out(&mut actor, out);
    world.exits(2, None, Some(15));
    world.hint(&mut actor);
    let back: Vec<String> = actor
        .queue()
        .unwrap()
        .into_iter()
        .map(|waiting| waiting.message_id)
        .collect();
    assert_eq!(back, ["u-3", "u-4"], "back in the queue, in order");
    assert_eq!(user_rows(&actor), ["u-1", "u-2", "u-3", "u-4"]);
    // Their rows are in the conversation: new words would part a row from what the tool is
    // given, and stand refused.
    let (reworded, _) = actor
        .reword(TurnId(3), "other words", None, world.tick())
        .unwrap();
    assert_eq!(reworded, clarp_kernel::journal::Reworded::InConversation);

    let (_, out) = actor.resume("user", world.tick()).unwrap();
    world.carry_out(&mut actor, out);
    assert_eq!(world.took, vec![1, 2, 3], "the first of them heads a turn");
    let together = clarp_kernel::told::together(&["second words", "third words"]);
    assert!(
        world.prompts[2].contains(&together),
        "and takes the other with it: {:?}",
        world.prompts
    );
    assert_eq!(
        user_rows(&actor),
        ["u-1", "u-2", "u-3", "u-4"],
        "no row of theirs is written twice"
    );
    world.says(3, "Both.");
    world.exits(3, Some(0), None);
    world.hint(&mut actor);
    assert!(actor.queue().unwrap().is_empty());

    let (mut world, mut actor) = three_waiting("together-user-stop");
    let (_, out) = actor.stop("user", world.tick()).unwrap();
    world.carry_out(&mut actor, out);
    world.exits(2, None, Some(15));
    world.hint(&mut actor);
    assert!(
        actor.queue().unwrap().is_empty(),
        "the user's own Stop ends them with the turn"
    );
}

/// The run of the user's messages a turn takes stops at a message the user only carried for
/// another agent (a coordination mark, which only the actor sees): it keeps its own turn, and
/// so does the user's message behind it.
#[test]
fn the_run_stops_at_another_agents_words_and_they_keep_their_own_turn() {
    let mut world = World::new("together-marked");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.send(&mut actor, "u-2", "first words", Admission::Queue);
    world.send(&mut actor, "u-3", "second words", Admission::Queue);
    let carried = Marks {
        coordination: Some("a-boss".to_string()),
        ..Marks::default()
    };
    let (_, out) = actor
        .send_marked(
            &message("u-c", "the boss's words"),
            Admission::Queue,
            None,
            &carried,
            world.tick(),
        )
        .unwrap()
        .unwrap();
    world.carry_out(&mut actor, out);
    world.send(&mut actor, "u-4", "third words", Admission::Queue);
    let waiting: Vec<(String, bool)> = actor
        .queue()
        .unwrap()
        .into_iter()
        .map(|waiting| (waiting.message_id, waiting.read_together))
        .collect();
    assert_eq!(
        waiting,
        vec![
            ("u-2".to_string(), true),
            ("u-3".to_string(), true),
            ("u-c".to_string(), false),
            ("u-4".to_string(), true),
        ]
    );

    world.says(1, "One.");
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(world.took, vec![1, 2]);
    let two = clarp_kernel::told::together(&["first words", "second words"]);
    assert!(world.prompts[1].contains(&two), "{:?}", world.prompts);
    assert!(!world.prompts[1].contains("the boss's words"));
    let left: Vec<String> = actor
        .queue()
        .unwrap()
        .into_iter()
        .map(|waiting| waiting.message_id)
        .collect();
    assert_eq!(left, ["u-c", "u-4"]);

    world.says(2, "Two.");
    world.exits(2, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(
        world.took,
        vec![1, 2, 4],
        "the carried words have a turn of their own"
    );
    assert!(!world.prompts[2].contains("third words"));
    world.says(4, "Boss.");
    world.exits(4, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(
        world.took,
        vec![1, 2, 4, 5],
        "and so does the message behind them"
    );
    assert!(world.prompts[3].contains("third words"));
    assert!(!world.prompts[3].contains("<clarp-queued-messages>"));
}

/// A turn of an agent whose tool failed to reach its provider (the words Claude Code says when
/// the machine's DNS is down), after it had begun its work.
fn a_turn_whose_connection_fails(name: &str) -> (World, Actor) {
    let mut world = World::new(name);
    world.profile.accounts = clarp_kernel::recovery::Accounts::Follow;
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "count the files", Admission::Queue);
    world.says(1, r#"{"session": "s1"}"#);
    world.says(1, "Counting.");
    world.hint(&mut actor);
    (world, actor)
}

const UNREACHABLE: &str =
    "API Error: Can't reach the API server. Check your connection (EAI_AGAIN)";

#[test]
fn a_turn_whose_network_is_gone_waits_for_it_says_so_and_goes_on_where_it_stood() {
    let (mut world, mut actor) = a_turn_whose_connection_fails("network-gone");
    world.write(1, Line::Err(UNREACHABLE.into()));
    world.exits(1, Some(1), None);
    world.network_up = false;
    world.hint(&mut actor);

    // The turn waits, and the network is checked at once, by the Host.
    let due = actor.retry_at().expect("the turn waits");
    assert!(due <= world.now_ms);
    let out = actor.retry_due(world.now_ms).unwrap();
    assert!(
        matches!(&out.actions[..], [Action::CheckNetwork { turn, attempts: 1 }] if *turn == TurnId(1)),
        "{:?}",
        out.actions
    );
    // Asked once: the check is not asked for again while it runs.
    assert!(actor.retry_due(world.now_ms).unwrap().actions.is_empty());
    world.carry_out(&mut actor, out);

    // It is gone: the turn says that it waits for the network, as a turn says it waits for an
    // account, and the network is checked again in five seconds. It never waits for an
    // account, and nothing says it failed.
    let checked_at = world.now_ms;
    let live = actor.status().live.expect("the turn holds the agent");
    assert!(live.waits_for_the_network);
    assert_eq!(actor.retry_at(), Some(checked_at + 5_000));
    assert_eq!(actor.waits_for_an_account(), None);
    let now = world.tick();
    assert_eq!(
        actor.shown_whole(now)["activity"]["headline"],
        "Waiting for the network"
    );
    assert_eq!(actor.shown_whole(now)["activity"]["state"], "limited");
    // A check whose answer comes again, late, changes nothing.
    let late = actor.network_checked(TurnId(1), 1, true, now).unwrap();
    assert!(late.actions.is_empty());
    assert!(actor.status().live.unwrap().waits_for_the_network);

    // Still gone at the next check, and the Host starts again meanwhile: the wait is in the
    // log, and the network is checked anew at once.
    world.now_ms = checked_at + 5_000;
    let out = actor.retry_due(world.now_ms).unwrap();
    // An answer of another wait of the turn, which lands while this check is asked for,
    // changes nothing either.
    let now = world.tick();
    let other = actor.network_checked(TurnId(1), 2, true, now).unwrap();
    assert!(other.actions.is_empty());
    assert!(actor.status().live.unwrap().waits_for_the_network);
    world.carry_out(&mut actor, out);
    assert_eq!(world.network_checks, 2);
    drop(actor);
    let mut actor = world.open();
    assert!(actor.retry_at().is_some_and(|at| at <= world.now_ms));
    let out = actor.retry_due(world.now_ms).unwrap();
    world.carry_out(&mut actor, out);
    assert_eq!(world.network_checks, 3);
    assert!(actor.status().live.unwrap().waits_for_the_network);

    // The network is back: the turn is tried again at once, on the same account, and told to
    // go on from where it stood, not given its message anew.
    world.network_up = true;
    let out = world.due(&mut actor).expect("the turn is tried again");
    assert!(
        matches!(&out.actions[..], [Action::Launch(order)] if order.turn == TurnId(1) && order.attempt == 2),
        "{:?}",
        out.actions
    );
    world.carry_out(&mut actor, out);
    let prompt = world.prompts.last().unwrap();
    assert!(
        prompt.contains("<clarp-turn-resumed>") && prompt.contains("count the files"),
        "{prompt}"
    );
    world.says(1, "Done.");
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    let status = actor.status();
    assert!(status.live.is_none());
    assert_eq!(status.last.unwrap().outcome, Outcome::Completed);
}

#[test]
fn a_turn_whose_network_stays_gone_ends_after_a_quarter_of_an_hour_and_says_why() {
    let (mut world, mut actor) = a_turn_whose_connection_fails("network-never");
    world.write(1, Line::Err(UNREACHABLE.into()));
    world.exits(1, Some(1), None);
    world.network_up = false;
    world.hint(&mut actor);
    let failed_at = world.now_ms;
    assert!(world.due(&mut actor).is_none(), "it is never tried again");
    let waited = world.now_ms - failed_at;
    assert!(
        (clarp_kernel::recovery::NETWORK_WAIT_MOST_MS
            ..clarp_kernel::recovery::NETWORK_WAIT_MOST_MS + 6_000)
            .contains(&waited),
        "{waited}"
    );
    assert!(world.network_checks > 170, "{}", world.network_checks);
    let status = actor.status();
    assert!(status.live.is_none());
    let Outcome::Failed { reason, kind } = status.last.unwrap().outcome else {
        panic!("the turn failed");
    };
    assert_eq!(kind, "connection");
    assert!(
        reason.starts_with("No network for 15 minutes") && reason.contains("EAI_AGAIN"),
        "{reason}"
    );
    let rows = actor.tail(5).unwrap().entries;
    assert!(
        rows.iter()
            .any(|row| matches!(&row.entry, Entry::Notice(notice)
            if notice.text.starts_with("This computer had no network for 15 minutes"))),
        "{rows:?}"
    );
}

#[test]
fn a_connection_that_fails_while_the_network_is_there_is_tried_for_a_minute() {
    let (mut world, mut actor) = a_turn_whose_connection_fails("network-there");
    let mut waits = Vec::new();
    loop {
        world.write(1, Line::Err(UNREACHABLE.into()));
        world.exits(1, Some(1), None);
        world.hint(&mut actor);
        let failed_at = world.now_ms;
        let Some(out) = world.due(&mut actor) else {
            break;
        };
        // To the second: the clock of the test moves on with each step.
        waits.push((world.now_ms - failed_at + 500) / 1_000 * 1_000);
        world.carry_out(&mut actor, out);
        assert_eq!(actor.waits_for_an_account(), None);
    }
    assert_eq!(waits, vec![2_000, 4_000, 8_000, 16_000, 30_000]);
    let Outcome::Failed { kind, .. } = actor.status().last.unwrap().outcome else {
        panic!("the turn failed");
    };
    assert_eq!(kind, "connection");
    let rows = actor.tail(5).unwrap().entries;
    assert!(
        rows.iter()
            .any(|row| matches!(&row.entry, Entry::Notice(notice)
            if notice.text.starts_with("Connection lost — retries exhausted"))),
        "{rows:?}"
    );
}

#[test]
fn a_timeout_keeps_its_three_attempts_while_the_network_is_there_and_waits_when_it_is_gone() {
    const STALLED: &str = "Turn timed out: no output for 600 s";
    let (mut world, mut actor) = a_turn_whose_connection_fails("network-timeout");
    // The first attempt stalls while the network is gone: the turn waits for the network.
    world.write(1, Line::Err(STALLED.into()));
    world.exits(1, Some(1), None);
    world.network_up = false;
    world.hint(&mut actor);
    let out = actor.retry_due(world.now_ms).unwrap();
    world.carry_out(&mut actor, out);
    assert!(actor.status().live.unwrap().waits_for_the_network);
    // Back: tried at once, and that attempt is none of the three.
    world.network_up = true;
    let out = world.due(&mut actor).expect("the turn is tried again");
    world.carry_out(&mut actor, out);
    // With the network there it stalls again and again: a second, then two, then it ends.
    let mut waits = Vec::new();
    loop {
        world.write(1, Line::Err(STALLED.into()));
        world.exits(1, Some(1), None);
        world.hint(&mut actor);
        let failed_at = world.now_ms;
        let Some(out) = world.due(&mut actor) else {
            break;
        };
        waits.push((world.now_ms - failed_at + 500) / 1_000 * 1_000);
        world.carry_out(&mut actor, out);
    }
    assert_eq!(waits, vec![1_000, 2_000]);
    let Outcome::Failed { kind, .. } = actor.status().last.unwrap().outcome else {
        panic!("the turn failed");
    };
    assert_eq!(kind, "timeout");
}

#[test]
fn a_wait_whose_checks_never_answer_ends_half_a_minute_after_its_quarter_hour() {
    use clarp_kernel::recovery::{NETWORK_ANSWER_MS, NETWORK_WAIT_MOST_MS};
    let (mut world, mut actor) = a_turn_whose_connection_fails("network-silent");
    world.write(1, Line::Err(UNREACHABLE.into()));
    world.exits(1, Some(1), None);
    world.hint(&mut actor);
    let failed_at = world.now_ms;
    // Every check is asked for, and none ever answers: its thread hung, or died.
    let mut asked = 0;
    while let Some(at) = actor.retry_at() {
        world.now_ms = world.now_ms.max(at);
        let out = actor.retry_due(world.now_ms).unwrap();
        for action in &out.actions {
            assert!(
                matches!(action, Action::CheckNetwork { .. }),
                "{:?}",
                out.actions
            );
            asked += 1;
        }
        assert!(asked < 100, "the wait never ends");
    }
    // It ends as a wait whose network never came back, and no sooner than its quarter hour
    // and the half minute a check has to answer.
    let waited = world.now_ms - failed_at;
    assert!(
        (NETWORK_WAIT_MOST_MS..NETWORK_WAIT_MOST_MS + NETWORK_ANSWER_MS + 1_000).contains(&waited),
        "{waited}"
    );
    assert!(asked >= 30, "asked again every half minute: {asked}");
    let Outcome::Failed { reason, kind } = actor.status().last.unwrap().outcome else {
        panic!("the turn failed");
    };
    assert_eq!(kind, "connection");
    assert!(reason.starts_with("No network for 15 minutes"), "{reason}");
    assert!(
        actor
            .tail(5)
            .unwrap()
            .entries
            .iter()
            .any(|row| matches!(&row.entry,
        Entry::Notice(notice) if notice.text.starts_with("This computer had no network")))
    );
}

// A turn ends for the user at its tool's own end line, while its process runs a moment longer
// (`clarp_actor::lingering`, issue 750).

/// The tool's own end of the turn, as the scripted tool prints it.
const ANSWERED: &str = r#"{"answered": true}"#;

/// How the turns of the conversation ended, on the rows that closed them.
fn turn_ends(actor: &Actor) -> Vec<(String, String)> {
    actor
        .tail(1_000)
        .unwrap()
        .entries
        .iter()
        .filter_map(|row| {
            Some((
                row.entry.id().to_string(),
                row.turn.as_ref()?.status.clone(),
            ))
        })
        .collect()
}

#[test]
fn a_turn_is_over_at_its_tools_end_line_and_its_process_is_followed_to_its_exit() {
    let mut world = World::new("over-at-answer");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.says(1, r#"{"reply": "Here it is."}"#);
    world.says(1, ANSWERED);
    world.hint(&mut actor);

    // The process still runs, and the turn is over: the agent rests, and the answer's row
    // says how the turn ended.
    let status = actor.status();
    assert!(status.live.is_none(), "the agent rests while its tool goes");
    assert_eq!(status.last.unwrap().outcome, Outcome::Completed);
    assert_eq!(
        turn_ends(&actor),
        [("r-1-1".to_string(), "completed".to_string())]
    );
    let spool = world.profile.spool_path(TurnId(1));
    assert!(spool.exists(), "its spool is read until the exit");

    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert!(!spool.exists(), "the exit lets it go");
    assert_eq!(
        turn_ends(&actor),
        [("r-1-1".to_string(), "completed".to_string())],
        "the exit changes nothing"
    );
}

#[test]
fn a_message_that_waits_is_launched_only_once_the_process_before_it_is_gone() {
    let mut world = World::new("waits-for-exit");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.send(&mut actor, "u-2", "next", Admission::Queue);
    world.says(1, r#"{"reply": "One."}"#);
    world.says(1, ANSWERED);
    world.hint(&mut actor);

    // Turn 1 is over and turn 2 has begun: its tool waits for turn 1's process.
    assert_eq!(actor.status().live.unwrap().turn, TurnId(2));
    assert_eq!(
        world.took,
        [1],
        "nothing is launched beside a process that runs"
    );
    world.hint(&mut actor);
    assert_eq!(world.took, [1]);

    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(world.took, [1, 2], "the exit launches it at once");
    world.says(2, "Two.");
    world.exits(2, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(world.took, [1, 2]);
    assert!(actor.status().live.is_none());
}

#[test]
fn a_tool_that_fails_after_its_whole_answer_leaves_the_turn_as_it_ended() {
    let mut world = World::new("fails-after-answer");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.says(1, r#"{"reply": "Done."}"#);
    world.says(1, ANSWERED);
    world.hint(&mut actor);
    world.exits(1, Some(1), None);
    world.hint(&mut actor);

    // The answer was whole: the turn stays completed, is not tried again, and no failure is
    // put under it.
    assert_eq!(actor.status().last.unwrap().outcome, Outcome::Completed);
    assert_eq!(actor.retry_at(), None);
    assert_eq!(world.took, [1]);
    assert_eq!(
        shown(&actor),
        [pair("u-1", "user: go"), pair("r-1-1", "agent: Done.")]
    );
}

#[test]
fn a_failure_or_a_call_that_runs_keeps_the_turn_to_its_exit() {
    let mut world = World::new("not-whole");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.says(1, r#"{"tool": "Bash", "id": "t1"}"#);
    world.says(1, ANSWERED);
    world.hint(&mut actor);
    assert_eq!(
        actor.status().live.unwrap().turn,
        TurnId(1),
        "a call still runs"
    );
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert!(actor.status().live.is_none());

    world.send(&mut actor, "u-2", "again", Admission::Queue);
    world.says(2, r#"{"fail": "it broke"}"#);
    world.says(2, ANSWERED);
    world.hint(&mut actor);
    assert_eq!(actor.status().live.unwrap().turn, TurnId(2), "it failed");
}

#[test]
fn a_stop_after_the_answer_ends_the_process_and_not_the_turn() {
    let mut world = World::new("stop-after-answer");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.says(1, r#"{"reply": "Done."}"#);
    world.says(1, ANSWERED);
    world.hint(&mut actor);

    let (told, out) = actor.stop("peter", world.tick()).unwrap();
    assert_eq!(told, 0, "no turn is told to end");
    assert!(
        out.actions.iter().any(|action| matches!(
            action,
            Action::Stop {
                turn: TurnId(1),
                ..
            }
        )),
        "its process is: {:?}",
        out.actions
    );
    world.carry_out(&mut actor, out);
    world.exits(1, None, Some(15));
    world.hint(&mut actor);
    assert_eq!(actor.status().last.unwrap().outcome, Outcome::Completed);
    assert_eq!(
        turn_ends(&actor),
        [("r-1-1".to_string(), "completed".to_string())]
    );
}

#[test]
fn after_a_restart_the_process_of_the_turn_before_is_waited_for() {
    let mut world = World::new("restart-lingering");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.says(1, r#"{"reply": "Done."}"#);
    world.says(1, ANSWERED);
    world.hint(&mut actor);
    drop(actor);

    // Its shim still listens when the Host comes back.
    let socket = world.profile.socket_path(TurnId(1));
    std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
    std::fs::write(&socket, b"").unwrap();
    let mut actor = world.open();
    assert_eq!(world.followed, [1], "it is followed to its exit");
    world.send(&mut actor, "u-2", "next", Admission::Queue);
    assert_eq!(world.took, [1], "nothing is launched before that");

    world.exits(1, Some(0), None);
    let _ = std::fs::remove_file(&socket);
    world.hint(&mut actor);
    assert_eq!(world.took, [1, 2]);
}

/// Claude Code's first line: the session it runs in.
fn claude_init(world: &mut World, turn: u64) {
    world.says(
        turn,
        r#"{"type":"system","subtype":"init","session_id":"sess-1"}"#,
    );
}

/// The id the Host gave turn `turn`'s message to Claude Code, which its result names.
fn claude_prompt(turn: u64) -> String {
    clarp_kernel::takeover::attempt_prompt_uuid("a1", turn, None, 1)
}

fn claude_result(prompts: &[&str]) -> String {
    json!({"type": "result", "subtype": "success", "is_error": false, "result": "",
           "user_message_uuids": prompts})
    .to_string()
}

#[test]
fn work_claude_left_in_the_background_keeps_the_turn_until_it_answers_again() {
    let mut world = World::new("background");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    let primary = claude_prompt(1);
    claude_init(&mut world, 1);
    claude_message(&mut world, 1, "a", "Starting it.", &["t1"]);
    let receipt = json!({"type": "user",
        "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1",
            "content": "Command running in background with ID: b1"}]},
        "toolUseResult": {"backgroundTaskId": "b1"}});
    world.says(1, &receipt.to_string());
    claude_message(&mut world, 1, "b", "It runs.", &[]);
    world.says(1, &claude_result(&[&primary]));
    world.hint(&mut actor);
    assert_eq!(
        actor.status().live.unwrap().turn,
        TurnId(1),
        "Claude Code answers again when its work is done"
    );

    let notified = json!({"type": "user", "message": {"role": "user", "content":
        "<task-notification><task-id>b1</task-id><tool-use-id>t1</tool-use-id><status>completed</status><summary>done</summary></task-notification>"}});
    world.says(1, &notified.to_string());
    claude_message(&mut world, 1, "c", "It finished.", &[]);
    world.says(1, &claude_result(&[&primary]));
    world.hint(&mut actor);
    assert!(actor.status().live.is_none(), "over at its last answer");
    assert_eq!(
        turn_ends(&actor),
        [("r-c".to_string(), "completed".to_string())]
    );
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert!(actor.status().live.is_none());
}

#[test]
fn a_message_read_into_the_turn_and_not_answered_keeps_it_open() {
    let mut world = World::new("joined-unanswered");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.write(
        1,
        Line::Shim(ShimEvent::InputOpen {
            shim_pid: 4_241,
            shim_start: "boot:1".into(),
            tool_pid: 4_242,
            tool_start: "boot:2".into(),
            group: 4_242,
            projects: world.root.join("projects"),
        }),
    );
    claude_init(&mut world, 1);
    claude_message(&mut world, 1, "a", "Working.", &[]);
    world.hint(&mut actor);

    // The user says more while it runs: the message is given to the running process.
    let mut more = message("u-2", "and the tests");
    more.trace_id = Some("trace-2".to_string());
    let now = world.tick();
    let (sent, out) = actor.send(&more, Admission::Queue, now).unwrap();
    world.carry_out(&mut actor, out);
    let joined = sent.turn.unwrap();
    let uuid = clarp_kernel::takeover::prompt_uuid("trace-2").unwrap();
    let now = world.tick();
    assert!(
        actor
            .steer_active(joined, uuid.clone(), "and the tests", now)
            .unwrap()
            .is_some()
    );
    world.says(
        1,
        &json!({"type": "user", "isReplay": true, "uuid": uuid}).to_string(),
    );
    // Its first result answers only the turn's own message.
    let primary = claude_prompt(1);
    world.says(1, &claude_result(&[&primary]));
    world.hint(&mut actor);
    assert_eq!(
        actor.status().live.unwrap().turn,
        TurnId(1),
        "the message it read is not answered yet"
    );

    claude_message(&mut world, 1, "b", "Tests pass.", &[]);
    world.says(1, &claude_result(&[&uuid]));
    world.hint(&mut actor);
    assert!(actor.status().live.is_none(), "answered, the turn is over");
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(world.took, [1], "it ran in the turn it joined");
}

#[test]
fn a_stopped_claude_turn_ends_at_its_result_and_the_next_waits_for_the_exit() {
    let mut world = World::new("stop-at-result");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    claude_init(&mut world, 1);
    claude_message(&mut world, 1, "a", "Halfway.", &["t1"]);
    world.hint(&mut actor);

    let (told, out) = actor.stop("peter", world.tick()).unwrap();
    assert_eq!(told, 1);
    world.carry_out(&mut actor, out);
    // Interrupted, Claude Code says at once that its turn is over, and exits later.
    world.says(
        1,
        r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":""}"#,
    );
    world.hint(&mut actor);
    let status = actor.status();
    assert!(status.live.is_none(), "over at its result");
    assert_eq!(
        status.last.unwrap().outcome,
        Outcome::stopped(clarp_kernel::control::Control::by("peter"))
    );
    assert_eq!(
        turn_ends(&actor),
        [("r-a".to_string(), "interrupted".to_string())]
    );
    assert!(
        chat(&actor.tail(10).unwrap())
            .iter()
            .any(|row| row.0 == "r-a" && row.2 == "t1 Interrupted"),
        "the call it was in is cut off: {:?}",
        chat(&actor.tail(10).unwrap())
    );

    // The user says something new: it begins, and is launched once the process is gone.
    world.send(&mut actor, "u-2", "instead", Admission::Queue);
    assert_eq!(actor.status().live.unwrap().turn, TurnId(2));
    assert_eq!(world.took, [1]);
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(world.took, [1, 2]);
}

#[test]
fn a_result_for_what_the_last_process_left_behind_does_not_end_the_turn() {
    let mut world = World::new("leftover-notification");
    world.backend = Arc::new(Claude::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    claude_init(&mut world, 1);
    // A resumed session answers the notification its last process left behind first, with a
    // result of its own that names no message of the turn.
    let leftover = json!({"type": "user", "message": {"role": "user", "content":
        "<task-notification><task-id>b9</task-id><tool-use-id>t9</tool-use-id><status>completed</status><summary>done</summary></task-notification>"}});
    world.says(1, &leftover.to_string());
    claude_message(&mut world, 1, "a", "The build is done.", &[]);
    world.says(1, &claude_result(&[]));
    world.hint(&mut actor);
    assert_eq!(
        actor.status().live.unwrap().turn,
        TurnId(1),
        "the user's message is not answered yet"
    );

    claude_message(&mut world, 1, "b", "Here is your answer.", &[]);
    world.says(1, &claude_result(&[&claude_prompt(1)]));
    world.hint(&mut actor);
    assert!(
        actor.status().live.is_none(),
        "over at the answer to its message"
    );
    assert_eq!(
        shown(&actor),
        [
            pair("u-1", "user: go"),
            pair("r-a", "agent: The build is done."),
            pair("r-b", "agent: Here is your answer."),
        ]
    );
    assert_eq!(
        turn_ends(&actor),
        [("r-b".to_string(), "completed".to_string())]
    );
}

#[test]
fn what_the_process_says_after_its_end_line_is_kept_as_the_turns() {
    let mut world = World::new("said-after-end");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.says(1, r#"{"reply": "Done."}"#);
    world.says(1, ANSWERED);
    world.hint(&mut actor);
    assert!(actor.status().live.is_none());
    world.says(1, r#"{"reply": "One more thing."}"#);
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    assert_eq!(
        shown(&actor),
        [
            pair("u-1", "user: go"),
            pair("r-1-1", "agent: Done."),
            pair("r-1-2", "agent: One more thing."),
        ]
    );
}

#[test]
fn a_shim_gone_before_its_end_line_was_read_lets_the_next_turn_go_on() {
    let mut world = World::new("gone-before-read");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.send(&mut actor, "u-2", "next", Admission::Queue);
    world.says(1, r#"{"reply": "Done."}"#);
    world.says(1, ANSWERED);
    // The shim goes without its exit in the spool, before the end line was read.
    world.shims.remove(&1);
    let now = world.tick();
    let out = actor.shim_gone(TurnId(1), 1, now).unwrap();
    world.carry_out(&mut actor, out);
    assert_eq!(
        turn_ends(&actor),
        [("r-1-1".to_string(), "completed".to_string())]
    );
    assert_eq!(
        world.took,
        [1, 2],
        "nothing waits for a process that is gone"
    );
}

#[test]
fn a_process_that_lingers_too_long_is_stopped_and_then_left_behind() {
    let mut world = World::new("lingers-too-long");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "go", Admission::Queue);
    world.send(&mut actor, "u-2", "next", Admission::Queue);
    world.says(1, r#"{"reply": "Done."}"#);
    world.says(1, ANSWERED);
    world.hint(&mut actor);
    let due = actor.linger_due_at().unwrap();
    assert!(due - world.now_ms >= 29_000, "it may run some 30 s");
    assert!(actor.linger_due(due - 1).unwrap().actions.is_empty());

    world.now_ms = due;
    let out = actor.linger_due(due).unwrap();
    assert!(
        matches!(
            out.actions[..],
            [Action::Stop {
                turn: TurnId(1),
                ..
            }]
        ),
        "{:?}",
        out.actions
    );
    world.carry_out(&mut actor, out);
    assert_eq!(world.took, [1], "the next waits for the Stop");

    // Its exit does not come: once the Stop has had its time, the next turn goes on.
    let due = actor.linger_due_at().unwrap();
    world.now_ms = due;
    let out = actor.linger_due(due).unwrap();
    world.carry_out(&mut actor, out);
    assert_eq!(world.took, [1, 2]);
    assert_eq!(actor.linger_due_at(), None);
    assert_eq!(actor.status().last.unwrap().id, TurnId(1));
}

/// Issue 745: a helper's chat holds the turns other agents give it. Once a chat is read as a
/// helper's, it stays one whatever the agent's role becomes, so nothing that entered its
/// Conversation view leaves it. A turn the Host began by itself for the agents (a schedule's
/// wake) is no conversation there.
#[test]
fn a_chat_once_read_as_a_helpers_keeps_the_turns_other_agents_gave_it() {
    let mut world = World::new("helper-chat");
    let mut actor = world.open();
    let (asked, marks) = from_an_agent("u-a1", "tr-1");
    let (_, out) = actor
        .send_marked(&asked, Admission::Queue, None, &marks, world.tick())
        .unwrap()
        .unwrap();
    world.carry_out(&mut actor, out);
    world.says(1, "Asked and answered.");
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    // A schedule wakes the agent: a turn for the agents, which no agent began.
    let wake = Message {
        origin: Origin::Trigger {
            name: "schedule".to_string(),
        },
        trace_id: Some("tr-2".to_string()),
        ..message("u-wake", "wake up")
    };
    let housekeeping = Marks {
        coordination: Some("a-self".to_string()),
        trace_named: true,
        user_word: false,
        wait_for_turn: false,
    };
    let (_, out) = actor
        .send_marked(&wake, Admission::Queue, None, &housekeeping, world.tick())
        .unwrap()
        .unwrap();
    world.carry_out(&mut actor, out);
    world.says(2, "Woke and said so.");
    world.exits(2, Some(0), None);
    world.hint(&mut actor);

    let conversation = |actor: &mut Actor, world: &mut World, helper: bool| -> Vec<String> {
        let asked = Which::chat(true).of_helper(helper).conversation_view(true);
        let which = actor.chat_of(asked, world.tick());
        actor
            .tail_of(100, which)
            .unwrap()
            .entries
            .iter()
            .map(|row| match &row.entry {
                Entry::Message(message) => message.text.clone(),
                Entry::Reply(reply) => reply.text.clone(),
                other => other.id().to_string(),
            })
            .collect()
    };
    // Never read as a helper's: the agents' turns are not the user's conversation.
    assert!(conversation(&mut actor, &mut world, false).is_empty());
    // A helper's: the agent's message and its answer; not the wake's answer.
    let helper = conversation(&mut actor, &mut world, true);
    assert_eq!(helper, ["from an agent", "Asked and answered."]);
    // The agent is a helper no more: what entered stays.
    assert_eq!(conversation(&mut actor, &mut world, false), helper);
    // And after a restart, from the log alone.
    drop(actor);
    let mut actor = world.open();
    assert_eq!(conversation(&mut actor, &mut world, false), helper);
}

/// Issue 798: two messages sent back to back to a tool that does not steer. The second waits,
/// and its turn starts in the very millisecond the first turn's answer and end come. Every row
/// is later than the row above it, and a reader of what is newer is given the first answer
/// before the second message: a client that orders by time, and keeps the order rows came in
/// on a tie, draws the conversation as it is.
#[test]
fn a_message_that_waited_for_its_turn_is_later_than_the_answer_before_it() {
    let mut world = World::new("row-order");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "first", Admission::Queue);
    let held = actor.head_revision();
    world.send(&mut actor, "u-2", "second", Admission::Queue);
    assert_eq!(actor.status().waiting, vec![TurnId(2)]);
    // The answer, the tool's end and the next turn's start, all at one time.
    let at = world.now_ms + 10;
    world.now_ms = at;
    {
        let shim = world.shims.get_mut(&1).expect("the first turn's shim");
        for entry in [
            Line::Out("ALPHA".to_string()),
            Line::Shim(ShimEvent::Exited {
                code: Some(0),
                signal: None,
            }),
        ] {
            shim.append(&Record { t: at, entry }).unwrap();
        }
    }
    world.shims.remove(&1);
    let out = actor.spool_changed(at).unwrap();
    world.carry_out(&mut actor, out);
    // Those who watch are told the second turn began where its message stands, a millisecond
    // after the answer: a working line placed by time is below the message.
    let watched = actor.shown_whole(world.tick());
    let began = watched["turn"]["started_at_ms"]
        .as_i64()
        .unwrap_or_default();
    assert!(
        began > at,
        "the turn is told it began after the answer: {watched}"
    );
    world.says(2, "BRAVO");
    world.exits(2, Some(0), None);
    world.hint(&mut actor);

    let shown = |page: &clarp_actor::conversation::Page| -> Vec<(String, i64)> {
        page.entries
            .iter()
            .map(|row| {
                let text = match &row.entry {
                    Entry::Message(message) => message.text.clone(),
                    Entry::Reply(reply) => reply.text.clone(),
                    other => other.id().to_string(),
                };
                (text, row.ts_ms)
            })
            .collect()
    };
    let rows = shown(&actor.tail_of(100, Which::chat(true)).unwrap());
    let texts: Vec<&str> = rows.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(texts, ["first", "ALPHA", "second", "BRAVO"]);
    for pair in rows.windows(2) {
        assert!(
            pair[0].1 < pair[1].1,
            "a row is later than the one above it: {rows:?}"
        );
    }
    let (answer, waited) = (rows[1].1, rows[2].1);
    assert_eq!(answer, at, "the answer keeps its time");
    assert_eq!(
        waited,
        at + 1,
        "the message that waited comes a millisecond after it"
    );
    // What is newer than the first message, in the order of its revisions: the first answer
    // before the second message.
    let newer = shown(&actor.after_of(held, 100, Which::chat(true)).unwrap());
    let texts: Vec<&str> = newer.iter().map(|(text, _)| text.as_str()).collect();
    assert_eq!(texts, ["ALPHA", "second", "BRAVO"], "{newer:?}");
}

/// Issue 801: a Stop while the agent works, with a call running and words being written. What
/// those who watched the turn were shown is what the conversation keeps: every message and
/// call they saw is a row, an answer they were shown is the conversation's answer (said at the
/// end, also with work before it), and the turn's count of calls is the one it kept.
#[test]
fn what_a_stopped_turn_showed_is_what_its_conversation_keeps() {
    let mut world = World::new("stop-shown");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "run it", Admission::Queue);
    world.says(1, r#"{"say": "I will run it."}"#);
    world.says(1, r#"{"tool": "Bash", "id": "t-1"}"#);
    world.says(1, r#"{"say": "Still waiting for it"}"#);
    world.hint(&mut actor);
    let (_, out) = actor.stop("peter", world.tick()).unwrap();
    world.carry_out(&mut actor, out);
    world.exits(1, None, Some(15));
    world.hint(&mut actor);

    let shown = actor.shown_whole(world.tick());
    let items = shown["items"].as_array().cloned().unwrap_or_default();
    let rows = actor.tail_of(100, Which::chat(true)).unwrap().entries;
    let stored = |id: &str| rows.iter().find(|row| row.entry.id() == id);
    let messages: Vec<&serde_json::Value> = items
        .iter()
        .filter(|item| item["kind"] == "message")
        .collect();
    assert_eq!(messages.len(), 2, "{shown}");
    for item in &messages {
        let row_id = item["row_id"].as_str().unwrap_or_default();
        let row = stored(row_id).unwrap_or_else(|| panic!("{row_id} is kept: {shown}"));
        // Shown as an answer exactly where the conversation keeps it as one.
        let answer = item["phase"] == "final";
        assert_eq!(answer, !row.commentary, "{row_id}: {shown}");
        assert_eq!(answer, row.session_rows.is_some(), "{row_id}: {shown}");
    }
    assert_eq!(
        messages[1]["phase"], "final",
        "the words the Stop cut off end the turn: {shown}"
    );
    let calls: Vec<&serde_json::Value> =
        items.iter().filter(|item| item["kind"] == "tool").collect();
    assert_eq!(calls.len(), 1, "{shown}");
    for item in &calls {
        let call_id = item["tool"]["call_id"].as_str().unwrap_or_default();
        assert!(stored(call_id).is_some(), "{call_id} is kept: {shown}");
        assert_eq!(item["status"], "interrupted", "{shown}");
    }
    let end = rows
        .iter()
        .find_map(|row| row.turn.clone())
        .expect("the turn ended");
    assert_eq!(end.status, "interrupted");
    assert_eq!(
        shown["turn"]["tool_count"],
        json!(end.tool_count),
        "the turn counts the calls it kept: {shown}"
    );
}

#[test]
fn dormant_read_only_log_matches_live_actor_tail_after_before_and_delivery() {
    let mut world = World::new("dormant-read-only-log");
    world.engine = Box::new(clarp_store_sqlite::SqliteEngine::new());
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "first question", Admission::Queue);
    world.says(1, r#"{"session": "native-s1", "say": "First answer."}"#);
    world.exits(1, Some(0), None);
    world.hint(&mut actor);
    world.send(&mut actor, "u-2", "second question", Admission::Queue);
    world.says(2, r#"{"say": "Second answer."}"#);
    world.exits(2, Some(0), None);
    world.hint(&mut actor);

    let meta = actor.dormant_log_meta();
    let head = actor.head_revision();
    let stop_generation = actor.status().stop_generation;
    let which = Which::chat(true);
    let expected_tail = actor.tail_of(100, actor.chat_read(which)).unwrap();
    let first_rev = expected_tail.entries[0].revision;
    let expected_after = actor
        .after_of(first_rev, 100, actor.chat_read(which))
        .unwrap();
    let last_id = expected_tail.entries.last().unwrap().entry.id().to_owned();
    let expected_before = actor
        .before_of(&last_id, 100, actor.chat_read(which))
        .unwrap();

    let scope = clarp_kernel::delivery::Scope {
        server_id: "srv-1".into(),
        agent_id: world.profile.agent_id.clone(),
        release: clarp_kernel::delivery::IN_PROCESS_RELEASE.into(),
        instance: "inst-1".into(),
    };
    let query = clarp_kernel::delivery::Query::default();
    let mut actor_turns = vec![json!({"id": "u-1", "role": "user", "trace_id": "t-1"})];
    let expected_delivery = actor.delivery(&mut actor_turns, &query, &scope);
    drop(actor);

    let committed = world
        .engine
        .read_committed(&world.profile.dir, standard_set("zstd").unwrap())
        .unwrap();
    let got_tail = clarp_actor::dormant_tail(&*committed, &meta, head, 100, which).unwrap();
    assert_eq!(got_tail, expected_tail);
    let got_after =
        clarp_actor::dormant_after(&*committed, &meta, head, first_rev, 100, which).unwrap();
    assert_eq!(got_after, expected_after);
    let got_before =
        clarp_actor::dormant_before(&*committed, &meta, head, &last_id, 100, which).unwrap();
    assert_eq!(got_before, expected_before);

    let mut dormant_turns = vec![json!({"id": "u-1", "role": "user", "trace_id": "t-1"})];
    let got_delivery = clarp_actor::dormant_delivery(
        &world.profile.agent_id,
        stop_generation,
        &mut dormant_turns,
        &query,
        &scope,
    );
    assert_eq!(dormant_turns, actor_turns);
    assert_eq!(got_delivery, expected_delivery);
}

#[test]
fn forced_stop_and_external_kill_use_the_same_words_across_every_backend() {
    for backend_id in ["claude", "codex", "opencode", "muse", "agy-acp"] {
        // 1. A Stop that the tool did not answer in time and had to be force-ended (SIGKILL).
        let mut world = World::new(&format!("forced-stop-{backend_id}"));
        world.backend = clarp_backend::by_id(backend_id).unwrap();
        let mut actor = world.open();
        world.send(&mut actor, "u-1", "go", Admission::Queue);
        let (_, out) = actor
            .stop(clarp_kernel::control::USER, world.tick())
            .unwrap();
        world.carry_out(&mut actor, out);
        world.exits(1, None, Some(9));
        world.hint(&mut actor);
        let end = actor
            .tail_of(20, Which::chat(true))
            .unwrap()
            .entries
            .into_iter()
            .find_map(|row| row.turn)
            .expect("forced stop turn end");
        assert_eq!(end.status, "interrupted", "{backend_id}");
        assert_eq!(
            end.reason.as_deref(),
            Some("Stopped (it did not answer, so it was ended)."),
            "{backend_id}: forced stop reason must match across every backend"
        );

        // 2. A Stop that the tool answered cleanly (SIGTERM) keeps the plain "Stopped." reason.
        let mut world = World::new(&format!("clean-stop-{backend_id}"));
        world.backend = clarp_backend::by_id(backend_id).unwrap();
        let mut actor = world.open();
        world.send(&mut actor, "u-1", "go", Admission::Queue);
        let (_, out) = actor
            .stop(clarp_kernel::control::USER, world.tick())
            .unwrap();
        world.carry_out(&mut actor, out);
        world.exits(1, None, Some(15));
        world.hint(&mut actor);
        let end = actor
            .tail_of(20, Which::chat(true))
            .unwrap()
            .entries
            .into_iter()
            .find_map(|row| row.turn)
            .expect("clean stop turn end");
        assert_eq!(end.status, "interrupted", "{backend_id}");
        assert_eq!(end.reason.as_deref(), Some("Stopped."), "{backend_id}");

        // 3. A process killed directly from outside without a Stop says so identically everywhere.
        let mut world = World::new(&format!("external-kill-{backend_id}"));
        world.backend = clarp_backend::by_id(backend_id).unwrap();
        let mut actor = world.open();
        world.send(&mut actor, "u-1", "go", Admission::Queue);
        world.exits(1, None, Some(9));
        world.hint(&mut actor);
        let rows = actor.tail_of(20, Which::chat(true)).unwrap().entries;
        let end = rows
            .iter()
            .find_map(|row| row.turn.clone())
            .expect("external kill turn end");
        assert_eq!(end.status, "interrupted", "{backend_id}");
        assert_eq!(
            end.reason.as_deref(),
            Some("The turn's process was ended from outside (SIGKILL)."),
            "{backend_id}: external kill reason must match across every backend"
        );
        let notice = rows
            .iter()
            .find(|row| row.entry.id() == "n-1-turn-interrupted")
            .expect("external kill notice row");
        assert!(
            matches!(
                &notice.entry,
                Entry::Notice(note) if note.text == "The turn's process was ended from outside (SIGKILL)."
            ),
            "{backend_id}: {notice:?}"
        );
    }
}

#[test]
fn cut_short_turn_respects_stop_waiting_user_and_automated_turn_exclusions() {
    // User Stop: no cut-short note.
    let mut world = World::new("cut-short-stop");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "work on task", Admission::Queue);
    let (_, out) = actor
        .stop(clarp_kernel::control::USER, world.tick())
        .unwrap();
    world.carry_out(&mut actor, out);
    let out = actor.shim_gone(TurnId(1), 1, world.tick()).unwrap();
    assert!(out.cut_short.is_none(), "user Stop must leave no note");

    // Newer waiting user message: no cut-short note.
    let mut world = World::new("cut-short-waiting-user");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "first task", Admission::Queue);
    world.send(&mut actor, "u-2", "newer task", Admission::Queue);
    let out = actor.shim_gone(TurnId(1), 1, world.tick()).unwrap();
    assert!(
        out.cut_short.is_none(),
        "a newer waiting user message suppresses the cut-short note"
    );

    // Compaction / janitor / made-way turns: no cut-short note.
    for trigger_name in [
        clarp_kernel::turn::COMPACTION,
        "janitor",
        clarp_kernel::turn::MADE_WAY,
    ] {
        let mut world = World::new(&format!("cut-short-skip-{trigger_name}"));
        let mut actor = world.open();
        let message = Message {
            id: "u-auto".into(),
            text: "automated".into(),
            origin: Origin::Trigger {
                name: trigger_name.to_owned(),
            },
            ..Message::default()
        };
        let (_, out) = actor
            .send(&message, Admission::Background, world.tick())
            .unwrap();
        world.carry_out(&mut actor, out);
        let out = actor.shim_gone(TurnId(1), 1, world.tick()).unwrap();
        assert!(
            out.cut_short.is_none(),
            "{trigger_name} turn must leave no cut-short note"
        );
    }

    // Unexpected disappearance of a user turn with nothing newer waiting: emits ONE note with
    // deterministic id and MADE_WAY origin.
    let mut world = World::new("cut-short-emits-note");
    let mut actor = world.open();
    world.send(&mut actor, "u-1", "ship the report", Admission::Queue);
    let out = actor.shim_gone(TurnId(1), 1, world.tick()).unwrap();
    let cut = out.cut_short.expect("cut-short note emitted");
    assert_eq!(cut.note.id, "u-cut-short-1");
    assert_eq!(cut.note.trace_id.as_deref(), Some("cut-short-1"));
    assert_eq!(
        cut.note.origin,
        Origin::Trigger {
            name: clarp_kernel::turn::MADE_WAY.to_owned()
        }
    );
    assert!(
        cut.note.text.contains("ship the report"),
        "note quotes original message: {}",
        cut.note.text
    );
}
