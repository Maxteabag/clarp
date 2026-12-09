use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use clarp_codec::standard_set;
use clarp_ports::log::{Item, Kinds, LogEngine};
use clarp_store_mem::MemEngine;

use super::*;
use crate::agent::Command;
use crate::control::Control;
use crate::turn::{Activity, RunOutcome, Turn, TurnId, Wait};

fn open(engine: &MemEngine) -> Recorder {
    Recorder::open(
        engine
            .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
            .unwrap(),
    )
    .unwrap()
}

/// Issue 798: Codex's two messages in one millisecond, then its command. The second message
/// is moved a millisecond after the first; the command's call, a row by itself written at
/// that same millisecond, is moved after it too, and keeps that time when it is written
/// again as it ends, whatever time it comes with then.
#[test]
fn a_call_written_first_is_later_than_the_row_above_it_and_keeps_that_time_when_it_ends() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    let row = |kind: u16, key: &str, at: i64| NewItem::new(kind, at, Vec::new()).keyed(key);
    let mut batch = recorder.batch();
    batch.item(row(kind::REPLY, "r-1", 100));
    batch.item(row(kind::REPLY, "r-2", 100));
    batch.item(row(kind::TOOL, "c-1", 100));
    batch.commit().unwrap();
    // It ends in a later write, told with the time it was first seen.
    let mut batch = recorder.batch();
    batch.item(row(kind::TOOL, "c-1", 100));
    batch.item(row(kind::REPLY, "r-3", 100));
    batch.commit().unwrap();
    // One that begins and ends in one write.
    let mut batch = recorder.batch();
    batch.item(row(kind::TOOL, "c-2", 100));
    batch.item(row(kind::TOOL, "c-2", 100));
    batch.commit().unwrap();
    let times: Vec<(String, i64)> = recorder
        .log()
        .read_after(0, kind::ROWS, 10)
        .unwrap()
        .into_iter()
        .map(|item| (item.key.unwrap_or_default(), item.ts_ms))
        .collect();
    let expected = [
        ("r-1", 100),
        ("r-2", 101),
        ("c-1", 102),
        ("c-1", 102),
        ("r-3", 103),
        ("c-2", 104),
        ("c-2", 104),
    ]
    .map(|(key, at)| (key.to_string(), at));
    assert_eq!(times, expected);
}

#[test]
fn journal_record_kind_numbers_are_distinct() {
    let mut declared = std::collections::BTreeMap::new();
    for &(name, number) in kind::RECORDED {
        let previous = declared.insert(number, name);
        assert!(
            previous.is_none(),
            "{name} and {previous:?} share record kind {number}"
        );
    }
}

/// The commands of a small working life, each with what a crash right after it must preserve.
/// One step of a script: a command applied to the recorder at a time.
type Step = Box<dyn Fn(&mut Recorder, i64) -> Result<Vec<Effect>, JournalError>>;

fn script() -> Vec<Step> {
    vec![
        Box::new(|r, t| {
            r.accept(b"first".to_vec(), Origin::User, t)
                .map(|a| a.effects)
        }),
        Box::new(|r, t| {
            r.accept(b"second".to_vec(), Origin::User, t)
                .map(|a| a.effects)
        }),
        Box::new(|r, t| r.handle(Command::TurnStarted { turn: TurnId(1) }, t)),
        Box::new(|r, t| {
            r.handle(
                Command::TurnMoved {
                    turn: TurnId(1),
                    activity: Activity::Tool {
                        name: "Bash".to_string(),
                    },
                },
                t,
            )
        }),
        Box::new(|r, t| {
            r.accept(
                b"from another agent".to_vec(),
                Origin::Agent {
                    agent_id: "arnold".to_string(),
                },
                t,
            )
            .map(|a| a.effects)
        }),
        Box::new(|r, t| {
            r.handle(
                Command::Stop {
                    by: Control::by("peter"),
                },
                t,
            )
        }),
        Box::new(|r, t| {
            r.handle(
                Command::TurnEnded {
                    turn: TurnId(1),
                    outcome: RunOutcome::Completed,
                },
                t,
            )
        }),
        Box::new(|r, t| {
            r.handle(
                Command::Resume {
                    by: "peter".to_string(),
                },
                t,
            )
        }),
        Box::new(|r, t| {
            r.accept(b"carry on".to_vec(), Origin::User, t)
                .map(|a| a.effects)
        }),
        Box::new(|r, t| {
            r.handle(
                Command::TurnEnded {
                    turn: TurnId(2),
                    outcome: RunOutcome::Completed,
                },
                t,
            )
        }),
        Box::new(|r, t| {
            r.handle(
                Command::TurnEnded {
                    // The user's "carry on" starts before the agent's message.
                    turn: TurnId(4),
                    outcome: RunOutcome::Completed,
                },
                t,
            )
        }),
        Box::new(|r, t| {
            r.handle(
                Command::TurnEnded {
                    turn: TurnId(3),
                    outcome: RunOutcome::Failed {
                        reason: "limit".to_string(),
                    },
                },
                t,
            )
        }),
        // A turn whose connection drops: it waits, is tried again, drops again, and
        // gives up. A crash at any of these leaves it where it was.
        Box::new(|r, t| {
            r.accept(b"over a bad line".to_vec(), Origin::User, t)
                .map(|a| a.effects)
        }),
        Box::new(|r, t| r.handle(Command::TurnStarted { turn: TurnId(5) }, t)),
        Box::new(|r, t| r.handle(dropped(5, t), t)),
        Box::new(|r, t| r.handle(Command::TurnRetried { turn: TurnId(5) }, t)),
        Box::new(|r, t| r.handle(Command::TurnStarted { turn: TurnId(5) }, t)),
        Box::new(|r, t| r.handle(dropped(5, t), t)),
        Box::new(|r, t| r.handle(Command::WaitOver { turn: TurnId(5) }, t)),
        // And one that is stopped while it waits.
        Box::new(|r, t| {
            r.accept(b"once more".to_vec(), Origin::User, t)
                .map(|a| a.effects)
        }),
        Box::new(|r, t| r.handle(dropped(6, t), t)),
        Box::new(|r, t| {
            r.handle(
                Command::Stop {
                    by: Control::by("peter"),
                },
                t,
            )
        }),
    ]
}

/// The connection of a turn's tool dropped: the turn waits a second for its next attempt.
fn dropped(turn: u64, now_ms: i64) -> Command {
    Command::TurnParked {
        turn: TurnId(turn),
        wait: Wait::Retry {
            until_ms: now_ms + 1_000,
            resume: false,
        },
        kind: "connection".to_string(),
        reason: "read ECONNRESET".to_string(),
    }
}

#[test]
fn a_crash_after_any_command_comes_back_in_the_same_state() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    for (step, command) in script().iter().enumerate() {
        command(&mut recorder, 1_000 + step as i64)
            .unwrap_or_else(|e| panic!("step {step}: {e}"));
        let before = recorder.agent().clone();
        drop(recorder); // the process dies here
        recorder = open(&engine);
        assert_eq!(
            recorder.agent(),
            &before,
            "after a crash following step {step}"
        );
    }
    assert_eq!(
        recorder.agent().settled(),
        6,
        "all six messages reached an end"
    );
    assert!(recorder.agent().live().is_none() && recorder.agent().waiting().next().is_none());
}

#[test]
fn a_message_and_its_turn_are_one_write() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    let accepted = recorder.accept(b"hello".to_vec(), Origin::User, 5).unwrap();
    assert_eq!(accepted.message_seq, 1);
    assert_eq!(
        accepted.effects,
        vec![Effect::StartTurn {
            turn: TurnId(1),
            message_seq: 1
        }]
    );
    let log = engine
        .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
        .unwrap();
    let items = log.read_after(0, Kinds::ALL, 10).unwrap();
    let kinds: Vec<u16> = items.iter().map(|item| item.kind).collect();
    assert_eq!(
        kinds,
        vec![kind::MESSAGE, kind::AGENT_EVENT, kind::AGENT_EVENT],
        "the message, its acceptance, its start"
    );
    assert_eq!(items[0].body, b"hello");
    assert_eq!(items[1].turn, Some(1));
}

/// A log whose next append fails, as a full disk would make it.
struct Failing {
    inner: Box<dyn AgentLog>,
    appends_left: Arc<AtomicUsize>,
}

impl AgentLog for Failing {
    fn append(&mut self, items: &[NewItem]) -> Result<Seq, LogError> {
        if self.appends_left.load(Ordering::SeqCst) == 0 {
            return Err(LogError::Storage("no space left on device".to_string()));
        }
        self.appends_left.fetch_sub(1, Ordering::SeqCst);
        self.inner.append(items)
    }
    fn last_seq(&self) -> Result<Seq, LogError> {
        self.inner.last_seq()
    }
    fn read_after(
        &self,
        after: Seq,
        kinds: Kinds,
        limit: usize,
    ) -> Result<Vec<Item>, LogError> {
        self.inner.read_after(after, kinds, limit)
    }
    fn read_before(
        &self,
        before: Seq,
        kinds: Kinds,
        limit: usize,
    ) -> Result<Vec<Item>, LogError> {
        self.inner.read_before(before, kinds, limit)
    }
    fn find(&self, key: &str) -> Result<Option<Item>, LogError> {
        self.inner.find(key)
    }
}

#[test]
fn when_the_log_cannot_be_written_nothing_happened() {
    let engine = MemEngine::new();
    let appends_left = Arc::new(AtomicUsize::new(1));
    let inner = engine
        .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
        .unwrap();
    let mut recorder = Recorder::open(Box::new(Failing {
        inner,
        appends_left: appends_left.clone(),
    }))
    .unwrap();
    recorder.accept(b"first".to_vec(), Origin::User, 1).unwrap();
    let before = recorder.agent().clone();

    let refused = recorder.accept(b"second".to_vec(), Origin::User, 2);
    assert!(
        matches!(refused, Err(JournalError::Log(_))),
        "the caller is told the message was not accepted"
    );
    assert_eq!(recorder.agent(), &before, "and the agent is as it was");
    assert_eq!(
        open(&engine).agent(),
        &before,
        "on disk too: no half of the message was kept"
    );

    appends_left.store(10, Ordering::SeqCst);
    let accepted = recorder
        .accept(b"second, again".to_vec(), Origin::User, 3)
        .unwrap();
    assert_eq!(
        accepted.effects,
        vec![],
        "the first turn is still live; the retried message waits"
    );
    assert_eq!(
        recorder.agent().waiting().count(),
        1,
        "and it was accepted once, not twice"
    );
}

#[test]
fn a_refused_command_writes_nothing() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    let refused = recorder.handle(
        Command::TurnEnded {
            turn: TurnId(9),
            outcome: RunOutcome::Completed,
        },
        1,
    );
    assert!(matches!(
        refused,
        Err(JournalError::Refused(Refusal::NotLive(TurnId(9))))
    ));
    let log = engine
        .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
        .unwrap();
    assert_eq!(log.last_seq().unwrap(), 0);
}

#[test]
fn a_log_that_cannot_have_happened_is_refused_at_open() {
    let engine = MemEngine::new();
    let mut log = engine
        .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
        .unwrap();
    let impossible = AgentEvent::Turn {
        turn: TurnId(1),
        change: crate::turn::TurnEvent::Started {
            at_ms: 1,
            takeover: None,
        },
    };
    log.append(&[event_item(&impossible, 1).unwrap()]).unwrap();
    log.append(&[NewItem::new(kind::AGENT_EVENT, 2, b"not json".to_vec())])
        .unwrap();
    drop(log);
    let opened = Recorder::open(
        engine
            .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
            .unwrap(),
    );
    assert!(
        matches!(opened, Err(JournalError::Illegal { seq: 1, .. })),
        "a start with no acceptance cannot have happened"
    );
}

/// A Stop's line as today's build writes it: who stopped, nothing more.
const TODAY_SETTLED: &str = r#"{"agent":"turn","turn":1,"change":{"event":"settled","outcome":{"outcome":"stopped","by":"user"},"at_ms":5}}"#;
const TODAY_REQUESTED: &str =
    r#"{"agent":"stop-requested","turn":1,"by":"agent:omar","at_ms":5}"#;
const TODAY_PAUSED: &str = r#"{"agent":"paused","by":"user","at_ms":5}"#;

#[test]
fn a_stop_written_by_todays_build_is_read_as_it_was_and_written_so_again() {
    // Read: who stopped, not known to the Host, for no reason given.
    let settled: AgentEvent = serde_json::from_str(TODAY_SETTLED).unwrap();
    let AgentEvent::Turn {
        change: crate::turn::TurnEvent::Settled { outcome, .. },
        ..
    } = &settled
    else {
        panic!("{settled:?}");
    };
    assert_eq!(outcome.stopped_by(), Some(Control::by("user")));
    let requested: AgentEvent = serde_json::from_str(TODAY_REQUESTED).unwrap();
    assert!(matches!(
        requested,
        AgentEvent::StopRequested { ref by, verified: false, ref reason, .. }
            if by == "agent:omar" && reason.is_empty()
    ));
    let paused: AgentEvent = serde_json::from_str(TODAY_PAUSED).unwrap();
    assert!(matches!(
        paused,
        AgentEvent::Paused { ref by, verified: false, ref reason, .. }
            if by == "user" && reason.is_empty()
    ));
    // Written: a Stop that is the user's claim and gives no reason is the same line.
    assert_eq!(serde_json::to_string(&settled).unwrap(), TODAY_SETTLED);
    assert_eq!(serde_json::to_string(&requested).unwrap(), TODAY_REQUESTED);
    assert_eq!(serde_json::to_string(&paused).unwrap(), TODAY_PAUSED);
}

#[test]
fn a_stop_written_by_this_build_is_read_by_todays_and_a_note_is_passed_by() {
    // Today's types, as today's build has them: they deny no field they do not know.
    #[derive(Deserialize)]
    #[serde(tag = "agent", rename_all = "kebab-case")]
    #[allow(dead_code)]
    enum TodayEvent {
        Turn { turn: u64, change: TodayChange },
        StopRequested { turn: u64, by: String, at_ms: i64 },
        Paused { by: String, at_ms: i64 },
    }
    #[derive(Deserialize)]
    #[serde(tag = "event", rename_all = "kebab-case")]
    #[allow(dead_code)]
    enum TodayChange {
        Settled { outcome: TodayOutcome, at_ms: i64 },
    }
    #[derive(Deserialize)]
    #[serde(tag = "outcome", rename_all = "kebab-case")]
    #[allow(dead_code)]
    enum TodayOutcome {
        Stopped { by: String },
    }
    let by = Control {
        actor: "agent:omar".to_string(),
        verified: true,
        reason: "it loops".to_string(),
    };
    let settled = AgentEvent::Turn {
        turn: TurnId(1),
        change: crate::turn::TurnEvent::Settled {
            outcome: crate::turn::Outcome::stopped(by.clone()),
            at_ms: 5,
        },
    };
    let line = serde_json::to_string(&settled).unwrap();
    assert_eq!(
        line,
        r#"{"agent":"turn","turn":1,"change":{"event":"settled","outcome":{"outcome":"stopped","by":"agent:omar","verified":true,"reason":"it loops"},"at_ms":5}}"#
    );
    let read: TodayEvent = serde_json::from_str(&line).unwrap();
    assert!(
        matches!(read, TodayEvent::Turn { change: TodayChange::Settled { outcome: TodayOutcome::Stopped { by }, .. }, .. } if by == "agent:omar")
    );
    let requested = AgentEvent::StopRequested {
        turn: TurnId(1),
        by: by.actor.clone(),
        verified: true,
        reason: by.reason.clone(),
        at_ms: 5,
    };
    let line = serde_json::to_string(&requested).unwrap();
    assert!(serde_json::from_str::<TodayEvent>(&line).is_ok(), "{line}");
    // The Stop of an agent that runs no turn: its pause is the one line that says whose Stop
    // it was, and today's build reads it as the pause it knows.
    let engine = MemEngine::default();
    let mut recorder = open(&engine);
    recorder
        .handle(Command::Stop { by: by.clone() }, 6)
        .unwrap();
    let items = recorder.log().read_after(0, kind::MACHINERY, 10).unwrap();
    let lines: Vec<String> = items
        .iter()
        .map(|item| String::from_utf8(item.body.clone()).unwrap())
        .collect();
    let paused =
        r#"{"agent":"paused","by":"agent:omar","verified":true,"reason":"it loops","at_ms":6}"#;
    assert_eq!(lines, vec![paused.to_string()]);
    assert!(matches!(
        serde_json::from_str::<TodayEvent>(paused).unwrap(),
        TodayEvent::Paused { by, .. } if by == "agent:omar"
    ));
    let read: AgentEvent = serde_json::from_str(paused).unwrap();
    assert!(matches!(
        read,
        AgentEvent::Paused { verified: true, ref reason, .. } if reason == "it loops"
    ));
    drop(recorder);

    // A repair's note is an event today's build does not know: it is written as a kind of
    // its own, which today's build passes by (it reads only events as events), so that it
    // still opens the agent. This build reads it back.
    let engine = MemEngine::default();
    let mut recorder = open(&engine);
    recorder
        .handle(Command::Repair { by: by.clone() }, 7)
        .unwrap();
    let items = recorder.log().read_after(0, kind::MACHINERY, 10).unwrap();
    let kinds: Vec<u16> = items.iter().map(|item| item.kind).collect();
    assert_eq!(kinds, vec![kind::NOTE]);
    assert_ne!(kind::NOTE, kind::AGENT_EVENT);
    drop(recorder);
    let reopened = open(&engine);
    let note = reopened.agent().note().unwrap();
    assert_eq!((&note.by, note.at_ms), (&by, 7));
}

fn message(key: &str, admission: Admission) -> Incoming {
    Incoming {
        key: Some(key.to_string()),
        body: key.as_bytes().to_vec(),
        origin: Origin::User,
        admission,
        coordination: None,
        user_word: false,
    }
}

#[test]
fn a_selected_takeover_survives_reopen_and_enters_the_next_message_once() {
    use crate::takeover::{Input, Selection, Start};
    use crate::turn::Outcome;

    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    for (at, id) in [(1, "u-first"), (2, "u-second"), (3, "u-third")] {
        recorder
            .accept_message(message(id, Admission::Queue), at)
            .unwrap();
    }
    let selected = Selection {
        into: TurnId(2),
        attempt: 1,
        fence: 128,
        trace: Some("trace-second".to_string()),
        start: Start {
            from: TurnId(1),
            session: "session-new".to_string(),
            input: Input::ClaudeFresh {
                first: "first text".to_string(),
            },
        },
    };
    let rows = |recorder: &Recorder| {
        recorder
            .log()
            .read_after(0, kind::ROWS, 10)
            .unwrap()
            .into_iter()
            .filter_map(|item| item.key)
            .collect::<Vec<_>>()
    };
    let select = Command::SelectTakeover {
        selected: selected.clone(),
    };
    assert!(recorder.handle(select.clone(), 4).unwrap().is_empty());
    drop(recorder);

    let mut recorder = open(&engine);
    assert_eq!(recorder.agent().selected_takeover(), Some(&selected));
    assert_eq!(rows(&recorder), ["u-first"]);
    assert!(
        recorder
            .handle(Command::ClearTakeover { from: TurnId(1) }, 5)
            .unwrap()
            .is_empty()
    );
    assert_eq!(recorder.agent().selected_takeover(), None);
    assert_eq!(rows(&recorder), ["u-first"]);
    recorder.handle(select, 6).unwrap();

    let mut batch = recorder.batch();
    batch
        .command(Command::FinishTakeover { from: TurnId(1) }, 7)
        .unwrap();
    assert_eq!(batch.agent().live_takeover(), Some(&selected.start));
    let committed = batch.commit().unwrap();
    assert!(matches!(
        committed.effects.as_slice(),
        [Effect::StartTurn {
            turn: TurnId(2),
            ..
        }]
    ));
    assert_eq!(rows(&recorder), ["u-first", "u-second"]);
    let end = recorder.agent().last().unwrap();
    assert_eq!(
        end.outcome,
        Outcome::Replaced {
            by: TurnId(2),
            trace: Some("trace-second".to_string()),
        },
    );
    let end = crate::conversation::TurnEnd::of(end, "u-first").unwrap();
    assert_eq!(end.status, "replaced");
    assert_eq!(end.replaced_by.as_deref(), Some("trace-second"));
    drop(recorder);

    let recorder = open(&engine);
    assert_eq!(recorder.agent().selected_takeover(), None);
    assert_eq!(recorder.agent().live_takeover(), Some(&selected.start));
    assert!(!recorder.agent().can_take_over(TurnId(2), TurnId(3), 1));
    assert_eq!(recorder.agent().user_stop_generation(), 0);
    assert!(!recorder.agent().is_paused());
    assert_eq!(rows(&recorder), ["u-first", "u-second"]);
}

#[test]
fn a_message_sent_twice_is_accepted_once() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    let first = recorder
        .accept_message(message("u-1", Admission::Queue), 1)
        .unwrap();
    assert_eq!((first.turn, first.duplicate), (Some(TurnId(1)), false));
    let again = recorder
        .accept_message(message("u-1", Admission::Queue), 2)
        .unwrap();
    assert!(again.duplicate, "the same id is the same message");
    assert_eq!(again.message_seq, first.message_seq);
    assert_eq!(again.effects, vec![], "and it starts nothing");
    assert_eq!(recorder.agent().next_turn(), TurnId(2), "one turn, not two");
    // The retry may arrive after a crash: the log remembers, not the process.
    drop(recorder);
    let mut recorder = open(&engine);
    assert!(
        recorder
            .accept_message(message("u-1", Admission::Queue), 3)
            .unwrap()
            .duplicate
    );
    let other = recorder
        .accept_message(message("u-2", Admission::Queue), 4)
        .unwrap();
    assert_eq!((other.turn, other.duplicate), (Some(TurnId(2)), false));
}

#[test]
fn a_same_batch_start_counts_showing_the_message_only_when_it_went_through_the_queue() {
    for (admission, expected) in [
        (Admission::Queue, 0),
        (Admission::Later, 3),
        (Admission::Background, 3),
    ] {
        let engine = MemEngine::new();
        let mut recorder = open(&engine);
        let accepted = recorder
            .accept_message(message("u-1", admission), 1)
            .unwrap();
        assert!(accepted.entered);
        assert!(recorder.unshown_waiting().next().is_none());
        assert_eq!(recorder.agent().queue_revision(), expected);
        let markers = recorder
            .log()
            .read_after(0, Kinds::only(kind::QUEUE_SHOWN), 10)
            .unwrap();
        assert_eq!(markers.len(), usize::from(expected != 0));
        assert!(markers.iter().all(|marker| marker.turn == Some(1)));
        drop(recorder);
        assert_eq!(open(&engine).agent().queue_revision(), expected);
    }
}

#[test]
fn a_message_left_for_later_enters_the_conversation_when_its_turn_starts() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    let rows = |r: &Recorder| {
        r.log()
            .read_after(0, kind::ROWS, 100)
            .unwrap()
            .into_iter()
            .map(|item| (item.key.unwrap_or_default(), item.turn))
            .collect::<Vec<_>>()
    };
    let first = recorder
        .accept_message(message("u-1", Admission::Later), 1)
        .unwrap();
    assert!(first.entered, "nothing was in its way: it is said at once");
    let said = recorder
        .accept_message(message("u-2", Admission::Queue), 2)
        .unwrap();
    assert!(
        !said.entered,
        "said while the agent is busy: waiting, and not in the conversation yet"
    );
    let later = recorder
        .accept_message(message("u-3", Admission::Later), 3)
        .unwrap();
    assert!(!later.entered);
    assert_eq!(
        rows(&recorder),
        vec![("u-1".to_string(), Some(1))],
        "what waits is in the queue, not in the conversation"
    );
    let before = recorder.conversation_seq();
    assert!(
        recorder
            .accept_message(message("u-3", Admission::Later), 4)
            .unwrap()
            .duplicate,
        "and it is still the same message when it is sent again"
    );
    assert_eq!(recorder.conversation_seq(), before);
    // The first turn ends, the second starts: its message enters, in the same write.
    let ended = |turn| Command::TurnEnded {
        turn: TurnId(turn),
        outcome: crate::turn::RunOutcome::Completed,
    };
    recorder.handle(ended(1), 5).unwrap();
    assert_eq!(
        rows(&recorder),
        vec![("u-1".to_string(), Some(1)), ("u-2".to_string(), Some(2))]
    );
    assert_eq!(recorder.conversation_seq(), recorder.last_seq());
    // The second ends, the third starts: now its message enters, in the same write.
    let effects = recorder.handle(ended(2), 6).unwrap();
    assert_eq!(
        effects,
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: later.message_seq
        }]
    );
    assert_eq!(
        rows(&recorder),
        vec![
            ("u-1".to_string(), Some(1)),
            ("u-2".to_string(), Some(2)),
            ("u-3".to_string(), Some(3))
        ]
    );
    assert_eq!(recorder.conversation_seq(), recorder.last_seq());
    // A restart finds the same conversation and the same newest change.
    let (seq, all) = (recorder.conversation_seq(), rows(&recorder));
    drop(recorder);
    let recorder = open(&engine);
    assert_eq!((recorder.conversation_seq(), rows(&recorder)), (seq, all));
    assert!(
        recorder
            .log()
            .find("u-3")
            .unwrap()
            .is_some_and(|item| item.kind == kind::MESSAGE),
        "the id finds the row, not the waiting copy"
    );
}

/// Issue 491: a message that must wait enters the conversation in the write that starts its
/// turn, whoever sent it, and its row keeps when it was sent. One that starts at once is
/// written as it always was.
#[test]
fn a_message_said_to_a_busy_agent_enters_the_conversation_when_its_turn_starts() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    let said = |key: &str, text: &str, origin: Origin, admission| Incoming {
        key: Some(key.to_string()),
        body: serde_json::to_vec(&serde_json::json!({ "id": key, "text": text })).unwrap(),
        origin,
        admission,
        coordination: None,
        user_word: false,
    };
    let items = |r: &Recorder, key: &str| {
        let all = r.log().read_after(0, Kinds::ALL, 1_000).unwrap();
        let of = all
            .into_iter()
            .filter(|item| item.key.as_deref() == Some(key));
        of.map(|item| (item.kind, item.ts_ms, item.turn, item.body))
            .collect::<Vec<_>>()
    };
    let rows = |r: &Recorder| {
        let all = r.log().read_after(0, kind::ROWS, 1_000).unwrap();
        all.into_iter()
            .map(|item| item.key.unwrap_or_default())
            .collect::<Vec<_>>()
    };
    let body = |text: &str, key: &str| {
        serde_json::to_vec(&serde_json::json!({ "id": key, "text": text })).unwrap()
    };
    let sent = |text: &str, key: &str, at: i64| {
        let row = serde_json::json!({ "id": key, "text": text, "sent_at_ms": at });
        serde_json::to_vec(&row).unwrap()
    };
    let ended = |turn| Command::TurnEnded {
        turn: TurnId(turn),
        outcome: RunOutcome::Completed,
    };

    // A free agent: the message starts at once and is written as it always was.
    let first = recorder
        .accept_message(said("u-m1", "one", Origin::User, Admission::Queue), 10)
        .unwrap();
    assert!(first.entered);
    assert_eq!(
        items(&recorder, "u-m1"),
        vec![(kind::MESSAGE, 10, Some(1), body("one", "u-m1"))],
        "no send time of its own: its row's time is when it was sent"
    );

    // The user, a trigger and a nameless agent each say something while it is busy: each
    // waits outside the conversation, the user's with its delivery receipt.
    let trigger = Origin::Trigger {
        name: "schedule".to_string(),
    };
    let nameless = Origin::Agent {
        agent_id: String::new(),
    };
    let mut waiting = Vec::new();
    for (key, origin, at) in [
        ("u-m2", Origin::User, 20),
        ("u-t3", trigger, 21),
        ("u-a4", nameless, 22),
    ] {
        let accepted = recorder
            .accept_message(said(key, key, origin, Admission::Queue), at)
            .unwrap();
        assert!(!accepted.entered && !accepted.duplicate, "{key}");
        assert_eq!(
            items(&recorder, key),
            vec![(
                kind::WAITING,
                at,
                accepted.turn.map(|t| t.0),
                body(key, key)
            )]
        );
        waiting.push(accepted);
    }
    assert_eq!(
        rows(&recorder),
        vec!["u-m1"],
        "nothing but the first is a row"
    );
    let ids = |r: &Recorder| r.agent().waiting().map(|q| q.id.0).collect::<Vec<_>>();
    assert_eq!(ids(&recorder), vec![2, 3, 4]);
    assert!(
        recorder.agent().deliveries().holds(2),
        "what was said keeps its receipt while it waits"
    );
    assert!(
        !recorder.agent().deliveries().holds(3),
        "a trigger's has none"
    );

    // The same id again: one item, and nothing new.
    let last = recorder.last_seq();
    let again = recorder
        .accept_message(said("u-m2", "u-m2", Origin::User, Admission::Queue), 23)
        .unwrap();
    assert!(again.duplicate && !again.entered);
    assert_eq!(again.message_seq, waiting[0].message_seq);
    assert_eq!(recorder.last_seq(), last);

    // The user rewords it while it waits, and takes the nameless agent's back.
    let reworded = recorder
        .reword(TurnId(2), |_| Ok(body("two, better", "u-m2")), 24)
        .unwrap();
    assert_eq!(reworded, Reworded::Done);
    recorder
        .handle(
            Command::Withdraw {
                turn: TurnId(4),
                by: "user".to_string(),
            },
            25,
        )
        .unwrap();
    assert_eq!(rows(&recorder), vec!["u-m1"]);

    // A crash between the acceptance and the start: what waits is still waiting, and no
    // row of it is there.
    drop(recorder);
    let mut recorder = open(&engine);
    assert_eq!(ids(&recorder), vec![2, 3]);
    assert_eq!(rows(&recorder), vec!["u-m1"]);

    // The first turn ends: the second starts, and its message enters in that very write,
    // with the words it was given last and the moment it was sent.
    let reworded_seq = recorder.agent().waiting().next().unwrap().message_seq;
    assert_ne!(reworded_seq, waiting[0].message_seq);
    let before = recorder.last_seq();
    let revision = recorder.agent().queue_revision();
    let effects = recorder.handle(ended(1), 30).unwrap();
    assert_eq!(
        effects,
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq: reworded_seq
        }],
        "the turn answers the reworded message"
    );
    let row = recorder.log().read_after(before, kind::ROWS, 10).unwrap();
    assert_eq!(
        row.iter()
            .map(|item| (item.kind, item.ts_ms, item.turn, item.body.clone()))
            .collect::<Vec<_>>(),
        vec![(kind::MESSAGE, 30, Some(2), sent("two, better", "u-m2", 20))],
        "the row stands where its turn starts, and keeps when it was sent"
    );
    assert_eq!(recorder.conversation_seq(), recorder.last_seq());
    assert_eq!(recorder.agent().queue_revision(), revision + 2);
    let mut recorder = open(&engine);
    assert_eq!(recorder.agent().queue_revision(), revision + 2);
    assert_eq!(
        recorder
            .reword(TurnId(2), |_| Ok(body("too late", "u-m2")), 31)
            .unwrap(),
        Reworded::NotWaiting,
        "once its turn has started there is nothing to reword"
    );
    assert_eq!(rows(&recorder), vec!["u-m1", "u-m2"]);
    recorder.handle(ended(2), 40).unwrap();
    assert_eq!(rows(&recorder), vec!["u-m1", "u-m2", "u-t3"]);
    let trigger_row = recorder.log().find("u-t3").unwrap().unwrap();
    assert_eq!(
        (trigger_row.kind, trigger_row.ts_ms, trigger_row.body),
        (kind::MESSAGE, 40, sent("u-t3", "u-t3", 21)),
        "a trigger's the same"
    );

    // A message the user wants now, while a turn runs: it ends that turn, and enters when
    // its own starts.
    let direct = recorder
        .accept_message(said("u-d5", "now", Origin::User, Admission::Direct), 50)
        .unwrap();
    assert!(!direct.entered);
    assert_eq!(direct.effects, vec![Effect::StopTurn { turn: TurnId(3) }]);
    assert_eq!(rows(&recorder), vec!["u-m1", "u-m2", "u-t3"]);
    recorder.handle(ended(3), 55).unwrap();
    assert_eq!(rows(&recorder), vec!["u-m1", "u-m2", "u-t3", "u-d5"]);
    recorder.handle(ended(5), 56).unwrap();

    // Held: background work waits, held, outside; what the user says after the hold starts
    // at once and is written as it always was.
    recorder
        .handle(
            Command::Stop {
                by: Control::by("user"),
            },
            60,
        )
        .unwrap();
    let background = recorder
        .accept_message(
            said("u-b6", "bg", trigger_of("schedule"), Admission::Background),
            61,
        )
        .unwrap();
    assert!(!background.entered);
    let after = recorder
        .accept_message(said("u-m7", "after", Origin::User, Admission::Queue), 62)
        .unwrap();
    assert!(after.entered);
    assert_eq!(
        items(&recorder, "u-m7"),
        vec![(kind::MESSAGE, 62, Some(7), body("after", "u-m7"))]
    );
    assert_eq!(
        rows(&recorder),
        vec!["u-m1", "u-m2", "u-t3", "u-d5", "u-m7"],
        "the taken back and the held are no rows"
    );
    // Each message is a waiting item or a row, never both at once: a row is only ever
    // written after its waiting copy, in the write that started its turn.
    for key in ["u-m2", "u-t3", "u-d5"] {
        let kinds: Vec<u16> = items(&recorder, key).iter().map(|item| item.0).collect();
        assert_eq!(kinds.last(), Some(&kind::MESSAGE), "{key}");
        assert_eq!(
            kinds.iter().filter(|k| **k == kind::MESSAGE).count(),
            1,
            "{key}"
        );
    }
}

/// A turn that waits to be tried again, or is on its way out after a Stop, is still the
/// agent's turn: what is sent meanwhile waits outside, and enters when its own turn starts.
#[test]
fn a_message_to_a_parked_or_a_stopping_turn_enters_when_its_own_turn_starts() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    let rows = |r: &Recorder| {
        let all = r.log().read_after(0, kind::ROWS, 100).unwrap();
        all.into_iter()
            .map(|item| item.key.unwrap_or_default())
            .collect::<Vec<_>>()
    };
    let ended = |turn| Command::TurnEnded {
        turn: TurnId(turn),
        outcome: RunOutcome::Completed,
    };
    recorder
        .accept_message(message("u-1", Admission::Queue), 1)
        .unwrap();
    recorder
        .handle(
            Command::TurnParked {
                turn: TurnId(1),
                wait: Wait::Retry {
                    until_ms: 5_000,
                    resume: false,
                },
                kind: "connection".to_string(),
                reason: "read ECONNRESET".to_string(),
            },
            2,
        )
        .unwrap();
    let to_parked = recorder
        .accept_message(message("u-2", Admission::Queue), 3)
        .unwrap();
    assert!(!to_parked.entered);
    assert_eq!(rows(&recorder), vec!["u-1"]);
    recorder
        .handle(Command::TurnRetried { turn: TurnId(1) }, 4)
        .unwrap();
    assert_eq!(
        rows(&recorder),
        vec!["u-1"],
        "trying again starts no other turn"
    );
    recorder.handle(ended(1), 5).unwrap();
    assert_eq!(rows(&recorder), vec!["u-1", "u-2"]);

    // Stopped: the turn is on its way out, and what the user says now waits for that
    // moment only, then runs, and enters as it starts.
    recorder
        .handle(
            Command::Stop {
                by: Control::by("user"),
            },
            6,
        )
        .unwrap();
    assert!(recorder.agent().stopping().is_some());
    let to_stopping = recorder
        .accept_message(message("u-3", Admission::Queue), 7)
        .unwrap();
    assert!(!to_stopping.entered);
    assert_eq!(rows(&recorder), vec!["u-1", "u-2"]);
    let effects = recorder.handle(ended(2), 8).unwrap();
    assert_eq!(
        effects,
        vec![Effect::StartTurn {
            turn: TurnId(3),
            message_seq: to_stopping.message_seq
        }]
    );
    assert_eq!(rows(&recorder), vec!["u-1", "u-2", "u-3"]);
}

/// A message said to a busy agent as a build before issue 491 wrote it: as a row at once,
/// with its turn, in one write. Answers where the row is.
fn said_as_before(recorder: &mut Recorder, key: &str, now_ms: i64) -> Seq {
    let message_seq = recorder.last_seq() + 1;
    let turn = recorder.agent().next_turn().0;
    let mut batch = recorder.batch();
    let mut item = NewItem::new(kind::MESSAGE, now_ms, key.as_bytes().to_vec()).in_turn(turn);
    item.key = Some(key.to_string());
    batch.item(item);
    let accept = Command::Accept {
        message_seq,
        origin: Origin::User,
        admission: Admission::Queue,
        coordination: None,
        user_word: false,
    };
    batch.command(accept, now_ms).unwrap();
    batch.commit().unwrap();
    message_seq
}

/// A log that a build before issue 491 wrote: a message said to a busy agent was put into
/// the conversation at once, and waits there. It stays where it is: its words cannot change,
/// and its turn starts without writing it again. (A start of the agent anew writes it anew:
/// `an_agent_started_again_has_a_conversation_that_begins_after_it`.)
#[test]
fn a_message_an_older_build_put_into_the_conversation_while_it_waited_stays_there() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    let rows = |r: &Recorder| {
        let all = r.log().read_after(0, kind::ROWS, 100).unwrap();
        all.into_iter()
            .map(|item| item.key.unwrap_or_default())
            .collect::<Vec<_>>()
    };
    recorder
        .accept_message(message("u-1", Admission::Queue), 1)
        .unwrap();
    let message_seq = said_as_before(&mut recorder, "u-2", 2);
    let mut recorder = open(&engine);
    assert_eq!(
        recorder.agent().waiting().count(),
        1,
        "its turn still waits"
    );
    assert_eq!(
        recorder.unshown_waiting().count(),
        0,
        "its row is already shown"
    );
    assert_eq!(rows(&recorder), vec!["u-1", "u-2"]);
    assert_eq!(
        recorder
            .reword(TurnId(2), |_| Ok(b"x".to_vec()), 3)
            .unwrap(),
        Reworded::InConversation
    );
    let effects = recorder
        .handle(
            Command::TurnEnded {
                turn: TurnId(1),
                outcome: RunOutcome::Completed,
            },
            4,
        )
        .unwrap();
    assert_eq!(
        effects,
        vec![Effect::StartTurn {
            turn: TurnId(2),
            message_seq
        }]
    );
    assert_eq!(rows(&recorder), vec!["u-1", "u-2"], "not written twice");
    assert!(!recorder.shown_waiting.contains(&TurnId(2)));
}

fn trigger_of(name: &str) -> Origin {
    Origin::Trigger {
        name: name.to_string(),
    }
}

#[test]
fn a_direct_message_is_recorded_as_one_and_replaces_the_live_turn() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    recorder
        .accept_message(message("u-1", Admission::Queue), 1)
        .unwrap();
    recorder
        .accept_message(message("u-2", Admission::Queue), 2)
        .unwrap();
    let direct = recorder
        .accept_message(message("u-3", Admission::Direct), 3)
        .unwrap();
    assert_eq!(direct.effects, vec![Effect::StopTurn { turn: TurnId(1) }]);
    let order = |r: &Recorder| r.agent().waiting().map(|q| q.id.0).collect::<Vec<_>>();
    assert_eq!(order(&recorder), vec![3, 2]);
    drop(recorder);
    assert_eq!(
        order(&open(&engine)),
        vec![3, 2],
        "the order survives a restart"
    );
}

#[test]
fn an_agent_started_again_has_a_conversation_that_begins_after_it() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    assert_eq!((recorder.floor(), recorder.conversation_seq()), (0, 0));
    // A message that is answered, one that was said and waits in the conversation (as a
    // build before issue 491 wrote it), one that waits outside it.
    recorder
        .accept_message(message("u-1", Admission::Queue), 1)
        .unwrap();
    let said = said_as_before(&mut recorder, "u-2", 2);
    let later = recorder
        .accept_message(message("u-3", Admission::Queue), 3)
        .unwrap();
    let waits = |r: &Recorder| -> Vec<(u64, Seq)> {
        let waiting = r.agent().waiting();
        waiting
            .map(|queued| (queued.id.0, queued.message_seq))
            .collect()
    };
    assert_eq!(waits(&recorder), vec![(2, said), (3, later.message_seq)]);
    // While its turn runs it is not started again, and nothing is written.
    let before = recorder.last_seq();
    assert_eq!(recorder.start_again(4).unwrap(), None);
    assert_eq!((recorder.last_seq(), recorder.floor()), (before, 0));
    // The turn is stopped, and ends; the mailbox is held meanwhile.
    recorder
        .handle(
            Command::Stop {
                by: Control::by("relaunch"),
            },
            5,
        )
        .unwrap();
    let ended = Command::TurnEnded {
        turn: TurnId(1),
        outcome: RunOutcome::Stopped {
            by: "relaunch".to_string(),
        },
    };
    recorder.handle(ended, 6).unwrap();
    let old_conversation = recorder.conversation_seq();
    assert!(old_conversation > 0);

    // Started again: one message is in the conversation already, and is written anew after
    // where the old conversation ends. The one that waits outside enters the new one when
    // it runs.
    assert_eq!(recorder.start_again(7).unwrap(), Some(1));
    let floor = recorder.floor();
    assert!(floor > old_conversation, "{floor}");
    let moved = waits(&recorder);
    assert_eq!(moved[1], (3, later.message_seq));
    assert!(moved[0].0 == 2 && moved[0].1 > floor, "{moved:?}");
    assert_eq!(
        recorder.conversation_seq(),
        moved[0].1,
        "the conversation is what was written after"
    );
    let kept = recorder
        .log()
        .read_after(moved[0].1 - 1, Kinds::only(kind::MESSAGE), 1)
        .unwrap();
    assert_eq!(kept[0].body, b"u-2".to_vec(), "in its own words");
    assert_eq!(recorder.agent().backend_session(), None);
    // The same message sent again is still the message that is known.
    let again = recorder
        .accept_message(message("u-2", Admission::Queue), 8)
        .unwrap();
    assert!(again.duplicate);

    // All of it is what a restart of the Host reads back.
    let state = recorder.agent().clone();
    drop(recorder);
    let mut recorder = open(&engine);
    assert_eq!(recorder.agent(), &state);
    assert_eq!(
        (recorder.floor(), recorder.conversation_seq()),
        (floor, moved[0].1)
    );
    // Started again once more with nothing said since: an empty conversation.
    recorder
        .handle(
            Command::Withdraw {
                turn: TurnId(2),
                by: "user".to_string(),
            },
            9,
        )
        .unwrap();
    assert_eq!(recorder.start_again(10).unwrap(), Some(0));
    assert!(recorder.floor() > floor);
    assert_eq!(recorder.conversation_seq(), 0, "nothing is in it yet");
}

#[test]
fn a_batch_is_one_write_and_a_refused_command_does_not_spoil_it() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    recorder.accept(b"go".to_vec(), Origin::User, 1).unwrap();
    let before = recorder.log().last_seq().unwrap();

    let mut batch = recorder.batch();
    batch
        .command(Command::TurnStarted { turn: TurnId(1) }, 10)
        .unwrap();
    let reply = batch.item(NewItem::new(kind::REPLY, 11, b"hello".to_vec()).keyed("r-1"));
    assert_eq!(
        batch.command(
            Command::TurnMoved {
                turn: TurnId(7),
                activity: Activity::Waiting
            },
            12
        ),
        Err(Refusal::NotLive(TurnId(7))),
        "a signal about another turn is refused"
    );
    batch
        .command(
            Command::TurnEnded {
                turn: TurnId(1),
                outcome: RunOutcome::Completed,
            },
            13,
        )
        .unwrap();
    batch.cursor(TurnId(1), 4_096, 13);
    assert!(
        batch.agent().live().is_none(),
        "the batch sees the turn as over"
    );
    let committed = batch.commit().unwrap();

    assert_eq!(committed.first_seq, before + 1);
    assert_eq!(
        recorder.log().find("r-1").unwrap().unwrap().seq,
        committed.seq_of(reply),
        "an item is where the batch said it would be"
    );
    assert_eq!(committed.last_seq, recorder.log().last_seq().unwrap());
    assert!(recorder.agent().live().is_none());
    assert_eq!(recorder.agent().settled(), 1);
    assert_eq!(recorder.spool_offset(TurnId(1)), 4_096);
    assert_eq!(
        recorder.spool_offset(TurnId(2)),
        0,
        "a cursor belongs to its turn"
    );
    let after = recorder.agent().clone();
    drop(recorder);
    let reopened = open(&engine);
    assert_eq!(reopened.agent(), &after);
    assert_eq!(
        reopened.spool_offset(TurnId(1)),
        4_096,
        "the cursor is rebuilt with the agent"
    );
}

#[test]
fn a_follow_up_enters_on_its_echo_and_an_unread_one_still_obeys_stop() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    recorder.accept(b"first".to_vec(), Origin::User, 1).unwrap();
    recorder
        .handle(Command::TurnStarted { turn: TurnId(1) }, 2)
        .unwrap();
    for (key, uuid) in [("u-two", "read"), ("u-three", "unread")] {
        let mut incoming = message(key, Admission::Queue);
        incoming.body = serde_json::to_vec(&serde_json::json!({"id": key})).unwrap();
        let accepted = recorder.accept_message(incoming, 3).unwrap();
        assert!(!accepted.entered);
        let turn = accepted.turn.unwrap();
        recorder
            .handle(
                Command::Join {
                    turn,
                    join: crate::steering::Join {
                        into: TurnId(1),
                        uuid: uuid.to_string(),
                        recovery: None,
                        together: false,
                    },
                },
                3,
            )
            .unwrap();
        assert_eq!(
            recorder
                .reword(turn, |_| panic!("the reserved text is immutable"), 4)
                .unwrap(),
            Reworded::NotWaiting
        );
        assert!(matches!(
            recorder.handle(
                Command::Withdraw {
                    turn,
                    by: "user".into()
                },
                5
            ),
            Err(JournalError::Refused(Refusal::NotWaiting(_))),
        ));
    }
    drop(recorder);
    let mut recorder = open(&engine);
    assert_eq!(recorder.agent().joins().len(), 2);
    assert_eq!(
        recorder
            .log()
            .read_after(0, Kinds::only(kind::MESSAGE), 10)
            .unwrap()
            .len(),
        1,
    );

    recorder
        .handle(Command::JoinRead { turn: TurnId(2) }, 6)
        .unwrap();
    assert!(
        recorder
            .handle(Command::JoinRead { turn: TurnId(2) }, 7)
            .is_err()
    );
    recorder
        .handle(Command::JoinSettled { turn: TurnId(2) }, 8)
        .unwrap();
    let rows = recorder
        .log()
        .read_after(0, Kinds::only(kind::MESSAGE), 10)
        .unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].turn, Some(2));
    assert_eq!(rows[1].ts_ms, 6);
    let steered: serde_json::Value = serde_json::from_slice(&rows[1].body).unwrap();
    assert_eq!(steered, serde_json::json!({"id": "u-two"}));

    recorder
        .handle(
            Command::Stop {
                by: Control::by("user"),
            },
            9,
        )
        .unwrap();
    let effects = recorder
        .handle(
            Command::TurnEnded {
                turn: TurnId(1),
                outcome: RunOutcome::Completed,
            },
            10,
        )
        .unwrap();
    assert!(effects.is_empty(), "Stop holds the follow-up left unread");
    assert!(recorder.agent().joins().is_empty());
    assert!(recorder.agent().holds(TurnId(3)));
    drop(recorder);

    let mut recorder = open(&engine);
    let effects = recorder
        .handle(Command::Resume { by: "user".into() }, 11)
        .unwrap();
    assert!(matches!(
        effects.as_slice(),
        [Effect::StartTurn {
            turn: TurnId(3),
            ..
        }]
    ));
    let rows = recorder
        .log()
        .read_after(0, Kinds::only(kind::MESSAGE), 10)
        .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2].turn, Some(3));
    let waited: serde_json::Value = serde_json::from_slice(&rows[2].body).unwrap();
    assert_eq!(
        waited,
        serde_json::json!({"id": "u-three", "sent_at_ms": 3})
    );
}

/// A user's send admitted behind a turn that runs, and the user's Stop, in one write: each
/// is where its own event is in the log, the Stop strictly after the admission, and the
/// agent folded from the log again holds the send as it was left.
#[test]
fn a_send_and_the_users_stop_in_one_write_are_each_at_its_own_position() {
    use crate::delivery::revision;
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    recorder
        .accept_message(message("u-1", Admission::Queue), 1)
        .unwrap();
    let mut batch = recorder.batch();
    batch
        .command(Command::TurnStarted { turn: TurnId(1) }, 2)
        .unwrap();
    batch.commit().unwrap();
    // Where turn 1 was launched: its send is handed over there.
    let launched = recorder
        .log()
        .read_after(0, Kinds::only(kind::AGENT_EVENT), 10)
        .unwrap()
        .into_iter()
        .find(|item| {
            let event: AgentEvent = serde_json::from_slice(&item.body).unwrap();
            matches!(
                event,
                AgentEvent::Turn {
                    turn: TurnId(1),
                    change: crate::turn::TurnEvent::Started { .. }
                }
            )
        })
        .expect("turn 1 was launched")
        .seq;
    recorder.take_deliveries();
    recorder.take_launched();

    let message_seq = recorder.last_seq() + 1;
    let mut batch = recorder.batch();
    let mut said = NewItem::new(kind::MESSAGE, 3, b"u-2".to_vec()).in_turn(2);
    said.key = Some("u-2".to_string());
    batch.item(said);
    let accept = Command::Accept {
        message_seq,
        origin: Origin::User,
        admission: Admission::Queue,
        coordination: None,
        user_word: false,
    };
    batch.command(accept, 3).unwrap();
    let stop = Command::Stop {
        by: Control::by("user"),
    };
    batch.command(stop, 4).unwrap();
    let committed = batch.commit().unwrap();

    // Where each event of the write is.
    let items = recorder
        .log()
        .read_after(committed.first_seq - 1, Kinds::only(kind::AGENT_EVENT), 10)
        .unwrap();
    let at = |found: &dyn Fn(&AgentEvent) -> bool| -> Seq {
        let item = items.iter().find(|item| {
            let event: AgentEvent = serde_json::from_slice(&item.body).unwrap();
            found(&event)
        });
        item.expect("the event is in the write").seq
    };
    let admitted = at(&|event| {
        matches!(
            event,
            AgentEvent::Turn {
                turn: TurnId(2),
                change: crate::turn::TurnEvent::Accepted { .. }
            }
        )
    });
    let fenced = at(&|event| matches!(event, AgentEvent::Paused { .. }));
    assert!(committed.first_seq < admitted && admitted < fenced);
    assert!(fenced <= committed.last_seq);

    let told: Vec<(u64, bool, bool, u64, u64)> = recorder
        .take_deliveries()
        .iter()
        .map(|send| (send.turn, send.fenced, send.handed, send.rev, send.seq))
        .collect();
    assert_eq!(
        told,
        [
            (2, false, false, 1, revision(admitted, 0)),
            (2, true, false, 2, revision(fenced, 0)),
        ],
        "admitted at its own event's position, fenced at the Stop's"
    );
    assert_eq!(recorder.agent().user_stop_generation(), 1);

    // Folded from the log: the same sends, at the same places. The turn that ran is not
    // over (it was asked to stop), so its send is held too, handed over at its launch.
    let held = recorder.agent().deliveries().clone();
    drop(recorder);
    let mut reopened = open(&engine);
    assert_eq!(reopened.agent().deliveries(), &held);
    let sends: Vec<(u64, bool, bool, u64, u64)> = reopened
        .agent()
        .deliveries()
        .sends()
        .map(|send| (send.turn, send.fenced, send.handed, send.rev, send.seq))
        .collect();
    assert_eq!(
        sends,
        [
            (1, false, true, 2, revision(launched, 0)),
            (2, true, false, 2, revision(fenced, 0)),
        ]
    );
    assert!(
        reopened.take_deliveries().is_empty(),
        "a fold tells nothing as changed"
    );
}

#[test]
fn a_batch_that_is_dropped_or_cannot_be_written_never_happened() {
    let engine = MemEngine::new();
    let appends_left = Arc::new(AtomicUsize::new(1));
    let inner = engine
        .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
        .unwrap();
    let mut recorder = Recorder::open(Box::new(Failing {
        inner,
        appends_left: appends_left.clone(),
    }))
    .unwrap();
    recorder.accept(b"go".to_vec(), Origin::User, 1).unwrap();
    let before = recorder.agent().clone();

    let mut dropped = recorder.batch();
    dropped
        .command(Command::TurnStarted { turn: TurnId(1) }, 2)
        .unwrap();
    drop(dropped);
    assert_eq!(recorder.agent(), &before, "a dropped batch changes nothing");

    let mut batch = recorder.batch();
    batch
        .command(Command::TurnStarted { turn: TurnId(1) }, 3)
        .unwrap();
    batch.cursor(TurnId(1), 100, 3);
    assert!(matches!(batch.commit(), Err(JournalError::Log(_))));
    assert_eq!(recorder.agent(), &before, "nor does one the disk refused");
    assert_eq!(recorder.spool_offset(TurnId(1)), 0);

    assert!(
        recorder.batch().commit().unwrap().is_empty(),
        "an empty batch writes nothing and succeeds"
    );
}

fn start_with_waiting_messages(recorder: &mut Recorder, into: u64, t: &mut i64) -> Vec<u64> {
    let mut next = |recorder: &mut Recorder, command: Command| {
        *t += 10;
        recorder.handle(command, *t).unwrap();
    };
    let taken = recorder.agent().waiting_together();
    for turn in &taken {
        let join = crate::steering::Join {
            into: TurnId(into),
            uuid: format!("together-{}", turn.0),
            recovery: None,
            together: true,
        };
        next(recorder, Command::Join { turn: *turn, join });
        next(recorder, Command::JoinRead { turn: *turn });
    }
    next(recorder, Command::TurnStarted { turn: TurnId(into) });
    for turn in &taken {
        next(recorder, Command::JoinSettled { turn: *turn });
    }
    taken.iter().map(|turn| turn.0).collect()
}

fn lost_with_nothing_done(recorder: &mut Recorder, into: u64, t: &mut i64) -> Vec<u64> {
    let taken = start_with_waiting_messages(recorder, into, t);
    *t += 10;
    recorder
        .handle(
            Command::TurnEnded {
                turn: TurnId(into),
                outcome: RunOutcome::Interrupted {
                    reason: "the tool ended and nothing said how".into(),
                },
            },
            *t,
        )
        .unwrap();
    taken
}

fn start_give_back_history(recorder: &mut Recorder, t: i64) {
    recorder.accept(b"first".to_vec(), Origin::User, t).unwrap();
    recorder
        .handle(Command::TurnStarted { turn: TurnId(1) }, t)
        .unwrap();
    for words in ["two", "three", "four", "five"] {
        recorder
            .accept(words.as_bytes().to_vec(), Origin::User, t)
            .unwrap();
    }
    recorder
        .handle(
            Command::TurnEnded {
                turn: TurnId(1),
                outcome: RunOutcome::Completed,
            },
            t,
        )
        .unwrap();
}

/// Issue 927: how often a message was given back is the log's, so a Host started again
/// counts on from where it was and ends the message with the third turn that did nothing.
#[test]
fn the_give_backs_of_a_message_are_counted_across_a_reopen() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    let mut t = 10;
    start_give_back_history(&mut recorder, t);
    let counts = |recorder: &Recorder| -> Vec<(u64, u32)> {
        recorder
            .agent()
            .waiting()
            .map(|queued| (queued.id.0, queued.given_back))
            .collect()
    };
    assert_eq!(
        lost_with_nothing_done(&mut recorder, 2, &mut t),
        vec![3, 4, 5]
    );
    drop(recorder);
    let mut reopened = open(&engine);
    assert_eq!(counts(&reopened), vec![(4, 1), (5, 1)]);
    assert_eq!(lost_with_nothing_done(&mut reopened, 3, &mut t), vec![4, 5]);
    drop(reopened);
    let mut reopened = open(&engine);
    assert_eq!(counts(&reopened), vec![(5, 2)]);
    assert_eq!(
        start_with_waiting_messages(&mut reopened, 4, &mut t),
        vec![5]
    );
    reopened
        .accept(b"sixth".to_vec(), Origin::User, t + 1)
        .unwrap();
    let after = reopened.last_seq();
    reopened
        .handle(
            Command::TurnEnded {
                turn: TurnId(4),
                outcome: RunOutcome::Interrupted {
                    reason: "the tool ended and nothing said how".into(),
                },
            },
            t + 2,
        )
        .unwrap();
    assert!(counts(&reopened).is_empty());
    assert!(matches!(
        reopened.agent().live(),
        Some(Turn::Starting(turn)) if turn.id == TurnId(6)
    ));
    assert_eq!(reopened.agent().last().unwrap().id, TurnId(4));
    assert!(!reopened.agent().deliveries().holds(5));
    // The ordinary queued settlement is replayable by a Host that never kept counts.
    let written = reopened
        .log()
        .read_after(after, Kinds::only(kind::AGENT_EVENT), 10)
        .unwrap();
    let events: Vec<AgentEvent> = written
        .iter()
        .map(|item| serde_json::from_slice(&item.body).unwrap())
        .collect();
    assert!(matches!(
        events.as_slice(),
        [
            AgentEvent::Turn {
                turn: TurnId(4),
                change: TurnEvent::Settled {
                    outcome: crate::turn::Outcome::Interrupted { .. },
                    ..
                },
            },
            AgentEvent::Turn {
                turn: TurnId(5),
                change: TurnEvent::Settled {
                    outcome: crate::turn::Outcome::Withdrawn { .. },
                    ..
                },
            },
            AgentEvent::Turn {
                turn: TurnId(6),
                change: TurnEvent::Started { .. },
            },
        ]
    ));
    let before = reopened.agent().clone();
    drop(reopened);
    assert_eq!(open(&engine).agent(), &before);
}

#[test]
fn a_legacy_give_back_journal_replays_a_third_return_and_next_start() {
    let engine = MemEngine::new();
    let mut recorder = open(&engine);
    let mut t = 10;
    start_give_back_history(&mut recorder, t);
    assert_eq!(
        lost_with_nothing_done(&mut recorder, 2, &mut t),
        vec![3, 4, 5]
    );
    assert_eq!(lost_with_nothing_done(&mut recorder, 3, &mut t), vec![4, 5]);
    assert_eq!(
        start_with_waiting_messages(&mut recorder, 4, &mut t),
        vec![5]
    );
    assert_eq!(recorder.agent().gathered(TurnId(4))[0].given_back, 2);
    drop(recorder);

    // The first two settlements need no cap decision and use the old wire shape.
    // Finish the history with what the old Host wrote after the third interruption.
    let mut log = engine
        .open(Path::new("/agents/a"), standard_set("zstd").unwrap())
        .unwrap();
    let at = t + 10;
    let ended = serde_json::json!({
        "agent": "turn", "turn": 4,
        "change": {
            "event": "settled", "at_ms": at,
            "outcome": {"outcome": "interrupted", "reason": "the process is gone"}
        }
    });
    let started = serde_json::json!({
        "agent": "turn", "turn": 5,
        "change": { "event": "started", "at_ms": at }
    });
    log.append(
        &[ended, started].map(|event| {
            NewItem::new(kind::AGENT_EVENT, at, serde_json::to_vec(&event).unwrap())
        }),
    )
    .unwrap();
    drop(log);

    let reopened = open(&engine);
    assert!(matches!(
        reopened.agent().live(),
        Some(Turn::Starting(turn)) if turn.id == TurnId(5)
    ));
}
