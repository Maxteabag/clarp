use super::super::Owner;
use super::*;
use crate::jobs::{JobBook, JobCommand, Worker};

const VERA: Owner<'static> = Owner {
    agent_id: "a1",
    session: "vera",
};
const T0: i64 = 1_000_000;

/// An agent with one enrolled goal, driven the way the Host drives it.
struct Driven {
    book: GoalBook,
    jobs: JobBook,
    plan_id: String,
    ids: u64,
    /// How the turn of each wake ended.
    wakes: Vec<(String, TurnSeen)>,
    busy: Option<(&'static str, &'static str)>,
    rested: Option<TurnSeen>,
    native: &'static str,
}

impl Driven {
    fn new() -> Self {
        let mut driven = Self {
            book: GoalBook::new(),
            jobs: JobBook::new(),
            plan_id: String::new(),
            ids: 0,
            wakes: Vec::new(),
            busy: None,
            rested: None,
            native: "s1",
        };
        let goal = json!({
            "outcome": "It is done", "criteria": ["It runs"], "limits": "None",
            "enroll": true,
        });
        let items = json!([{ "id": "one", "title": "The first step" }]);
        let change = driven
            .with_world(T0, |book, world| {
                book.create(VERA, "ship", "Ship it", &items, Some(&goal), world)
            })
            .unwrap();
        driven.plan_id = change.plan.plan_id.clone();
        driven.keep(&change, T0);
        driven
    }

    fn with_world<T>(
        &mut self,
        now: i64,
        ask: impl FnOnce(&GoalBook, &mut World<'_>) -> T,
    ) -> T {
        let ids = &mut self.ids;
        let mut token = |bytes: usize| {
            *ids += 1;
            format!("{:0width$x}", *ids, width = bytes * 2)
        };
        let jobs = &self.jobs;
        let mut world = World {
            now_ms: now,
            native_session: self.native,
            queue_revision: 0,
            token_hex: &mut token,
            has_job: &|id, generation| {
                jobs.get(id).is_some_and(|job| job.generation == generation)
            },
        };
        ask(&self.book, &mut world)
    }

    fn keep(&mut self, change: &Change, now: i64) {
        let record = self.book.record(change, now);
        self.book.apply(&record);
    }

    fn act(&mut self, now: i64, action: &str, data: Value) {
        let plan_id = self.plan_id.clone();
        let revision = self.book.plan(&plan_id).unwrap().revision;
        let change = self
            .with_world(now, |book, world| {
                book.act(&plan_id, revision, action, &data, world)
            })
            .unwrap();
        self.keep(&change, now);
    }

    /// Looks at the goal and writes what the look comes to. Answers the wake, if it is one.
    fn look(&mut self, now: i64) -> Option<(String, String)> {
        let ids = &mut self.ids;
        let mut token = |bytes: usize| {
            *ids += 1;
            format!("{:0width$x}", *ids, width = bytes * 2)
        };
        let jobs = &self.jobs;
        let wakes = &self.wakes;
        let mut seen = Seen {
            now_ms: now,
            session: "vera",
            native_session: self.native,
            busy: self.busy,
            rested: self.rested.as_ref(),
            job: &|id| jobs.get(id),
            wake: &|id| {
                let found = wakes.iter().find(|(request, _)| request == id);
                found.map(|(_, turn)| turn.clone())
            },
            token_hex: &mut token,
        };
        match self.book.look(&self.plan_id, &mut seen) {
            Looked::Nothing => None,
            Looked::Noted(change) => {
                self.keep(&change, now);
                None
            }
            Looked::Wake {
                change,
                request_id,
                prompt,
            } => {
                self.keep(&change, now);
                Some((request_id, prompt))
            }
        }
    }

    /// The turn of a wake ends this way, and the owner rests again.
    fn wake_ends(&mut self, request_id: &str, outcome: &str, at: i64) {
        let turn = TurnSeen {
            outcome: outcome.to_string(),
            started: true,
            ended_at_ms: at,
            ..TurnSeen::default()
        };
        self.wakes.push((request_id.to_string(), turn.clone()));
        self.rested = Some(turn);
    }

    fn state(&self) -> &Map<String, Value> {
        let plan = self.book.plan(&self.plan_id).unwrap();
        &plan.goal.as_ref().unwrap().continuation
    }

    fn history_kinds(&self) -> Vec<String> {
        let plan = self.book.plan(&self.plan_id).unwrap();
        let history = &plan.goal.as_ref().unwrap().history;
        history
            .iter()
            .map(|entry| plain(entry.get("kind")))
            .collect()
    }
}

#[test]
fn an_enrolled_goal_that_is_due_wakes_its_owner_when_it_rests() {
    let mut d = Driven::new();
    assert_eq!(d.book.next_due(), Some(T0 + 120_000));
    // Not due yet: the owner is seen to rest, which is written once and not again.
    assert_eq!(d.look(T0 + 1_000), None);
    assert_eq!(d.state()["observed_state"], "idle");
    let seen_at = d.state()["observed_at"].clone();
    assert_eq!(d.look(T0 + 2_000), None);
    assert_eq!(
        d.state()["observed_at"],
        seen_at,
        "a look that sees the same writes nothing"
    );

    let revision = d.book.plan(&d.plan_id).unwrap().revision;
    let (request_id, prompt) = d.look(T0 + 120_000).unwrap();
    assert!(request_id.starts_with(WAKE_PREFIX), "{request_id}");
    assert!(
        prompt.starts_with("Continue your durable outcome commitment."),
        "{prompt}"
    );
    assert!(
        prompt.contains(&format!("clarp-goal get {}\n", d.plan_id)),
        "{prompt}"
    );
    assert!(
        prompt.contains("Continuation: Awaiting owner checkpoint\n"),
        "{prompt}"
    );
    assert_eq!(d.state()["state"], "admitted");
    assert_eq!(d.state()["attempts"], 1);
    assert_eq!(d.state()["due_at"], json!(T0 + 240_000));
    assert_eq!(d.state()["request_id"], request_id.as_str());
    let kinds = d.history_kinds();
    assert_eq!(
        kinds[kinds.len() - 2..],
        ["wake_claim", "dispatch_admitted"]
    );
    let plan = d.book.plan(&d.plan_id).unwrap();
    assert_eq!(
        plan.revision, revision,
        "a wake does not make the owner's copy stale"
    );
    assert_eq!(d.book.next_due(), Some(T0 + 240_000));
}

#[test]
fn an_owner_that_works_is_not_woken_and_the_goal_says_why() {
    let mut d = Driven::new();
    d.busy = Some(("working", "Owner has live or queued work"));
    assert_eq!(d.look(T0 + 120_000), None);
    assert_eq!(d.state()["observed_state"], "working");
    assert_eq!(d.state()["state"], "ready");
    d.busy = None;
    assert!(d.look(T0 + 130_000).is_some());
}

#[test]
fn a_goal_whose_owner_has_another_conversation_now_is_not_woken() {
    let mut d = Driven::new();
    d.native = "s2";
    assert_eq!(d.look(T0 + 120_000), None);
    assert_eq!(d.state()["observed_state"], "owner_changed");
    assert_eq!(
        d.state()["observed_reason"],
        "Native conversation changed; explicit re-enrollment required"
    );
}

#[test]
fn a_wake_that_no_checkpoint_follows_is_tried_again_later_each_time_and_then_given_up() {
    let mut d = Driven::new();
    let mut now = T0 + 120_000;
    let mut waits = Vec::new();
    for attempt in 1..=5 {
        let (request_id, _) = d.look(now).unwrap();
        assert_eq!(d.state()["attempts"], attempt);
        let due = d.state()["due_at"].as_i64().unwrap();
        waits.push(due - now);
        // The owner answers and rests, without a word about the goal.
        d.wake_ends(&request_id, "completed", now + 5_000);
        assert_eq!(d.look(now + 6_000), None, "not before it is due again");
        now = due;
    }
    assert_eq!(waits, [120_000, 240_000, 480_000, 960_000, 1_920_000]);
    assert!(
        d.history_kinds()
            .contains(&"execution_observed".to_string())
    );
    // The sixth time nobody is woken: a person has to look.
    assert_eq!(d.look(now), None);
    assert_eq!(d.state()["state"], "attention");
    assert_eq!(
        d.state()["reason"],
        "Recovery attempt limit reached; checkpoint or resume to continue"
    );
    assert_eq!(d.look(now + 3_600_000), None);
    assert_eq!(
        d.book.next_due(),
        None,
        "nothing is due while it waits for a person"
    );

    // A checkpoint begins anew.
    let later = now + 7_200_000;
    d.act(
        later,
        "checkpoint",
        json!({ "progress": "On it again", "next_work": "The rest" }),
    );
    assert_eq!(d.state()["state"], "ready");
    assert_eq!(d.state()["attempts"], 0);
    assert!(d.look(later + 120_000).is_some());
}

#[test]
fn a_wake_whose_turn_failed_is_said_and_counted() {
    let mut d = Driven::new();
    let now = T0 + 120_000;
    let (request_id, _) = d.look(now).unwrap();
    let mut turn = TurnSeen {
        outcome: "failed".to_string(),
        started: true,
        ended_at_ms: now + 3_000,
        ..TurnSeen::default()
    };
    d.wakes.push((request_id.clone(), turn.clone()));
    d.rested = Some(turn.clone());
    assert_eq!(d.look(now + 4_000), None);
    let reason = plain(d.state().get("reason"));
    assert!(
        reason
            .starts_with("Wake started and failed: Its turn failed; attempt 1 of 5; next try "),
        "{reason}"
    );
    assert!(reason.ends_with(" UTC"), "{reason}");
    assert_eq!(d.state()["undelivered_request_id"], request_id.as_str());
    assert!(d.history_kinds().contains(&"wake_failed".to_string()));
    assert_eq!(d.look(now + 5_000), None, "it is said once");
    let said = d
        .history_kinds()
        .iter()
        .filter(|kind| *kind == "wake_failed")
        .count();
    assert_eq!(said, 1);

    // The next wake has an id of its own. No account with usage is not the goal's failure.
    let (second, _) = d.look(now + 240_000).unwrap();
    assert_ne!(second, request_id);
    turn.code = "usage_limit".to_string();
    turn.ended_at_ms = now + 250_000;
    d.wakes.push((second, turn.clone()));
    d.rested = Some(turn);
    assert_eq!(d.look(now + 260_000), None);
    assert_eq!(d.state()["capacity_failures"], 1);
    let reason = plain(d.state().get("reason"));
    assert!(
        reason.starts_with("Wake started and failed: no account with usage; next try "),
        "{reason}"
    );
}

#[test]
fn a_goal_that_waits_for_a_job_is_woken_when_the_job_ends() {
    let mut d = Driven::new();
    let register = JobCommand::Register {
        queued: false,
        id: "build-1".to_string(),
        kind: "build".to_string(),
        title: "The build".to_string(),
        detail: String::new(),
        worker: Worker::none(),
        restart_cancelled: false,
        started_trace_id: String::new(),
        heartbeat_timeout_ms: None,
        metadata: Value::Null,
    };
    let change = d.jobs.decide(register, T0, 1).unwrap();
    d.jobs.apply(&change.record.unwrap());
    let due = T0 + 3_600_000;
    d.act(
        T0 + 1_000,
        "checkpoint",
        json!({
            "progress": "Build launched", "next_work": "Read its result",
            "continuation": {
                "kind": "dependency", "key": "build-1", "reason": "Waiting for the build",
                "due_at": due, "job_handle": "bg1:1:build-1",
            },
        }),
    );
    assert_eq!(d.state()["state"], "waiting");
    assert_eq!(d.look(T0 + 60_000), None, "the job still runs");
    assert_eq!(d.book.next_due(), Some(due));

    let finish = JobCommand::Finish {
        id: "build-1".to_string(),
        generation: 1,
        worker: Worker::none(),
        failed: None,
    };
    let change = d.jobs.decide(finish, T0 + 90_000, 2).unwrap();
    d.jobs.apply(&change.record.unwrap());
    let (_, prompt) = d.look(T0 + 91_000).unwrap();
    assert!(
        prompt.contains("Continuation: Background job succeeded\n"),
        "{prompt}"
    );
    assert!(prompt.contains("\"outcome\": \"succeeded\""), "{prompt}");
    assert_eq!(d.state()["dependency_result"]["key"], "build-1");
    assert!(d.history_kinds().contains(&"dependency_result".to_string()));
}

#[test]
fn a_dependency_that_is_not_met_by_its_deadline_wakes_the_owner_to_look() {
    let mut d = Driven::new();
    let due = T0 + 600_000;
    d.act(
        T0 + 1_000,
        "checkpoint",
        json!({
            "progress": "Asked", "next_work": "Read the answer",
            "continuation": {
                "kind": "dependency", "key": "answer", "reason": "Waiting for an answer",
                "due_at": due,
            },
        }),
    );
    assert_eq!(d.look(due - 1), None);
    let (_, prompt) = d.look(due).unwrap();
    assert!(
        prompt.contains(
            "Continuation: External dependency deadline passed; inspect its actual outcome\n"
        ),
        "{prompt}"
    );
}

#[test]
fn a_stop_pauses_every_goal_that_is_being_worked() {
    let mut d = Driven::new();
    let changes = d.with_world(T0 + 5_000, |book, world| {
        book.stopped("User stopped this agent", world)
    });
    assert_eq!(changes.len(), 1);
    d.keep(&changes[0], T0 + 5_000);
    assert_eq!(d.book.plan(&d.plan_id).unwrap().status, "paused");
    assert_eq!(d.state()["reason"], "User stopped this agent");
    assert_eq!(d.look(T0 + 120_000), None, "a paused goal wakes nobody");
    assert_eq!(d.book.next_due(), None);
    let again = d.with_world(T0 + 6_000, |book, world| book.stopped("again", world));
    assert!(again.is_empty(), "what is paused is not paused again");
}

#[test]
fn the_words_of_a_prompt_are_written_as_python_writes_them() {
    assert_eq!(python_json(&json!(null)), "null");
    assert_eq!(
        python_json(&json!({ "key": "build-1", "n": [1, 2], "ok": true })),
        r#"{"key": "build-1", "n": [1, 2], "ok": true}"#
    );
    assert_eq!(
        python_json(&json!([["notes.md", 3]])),
        r#"[["notes.md", 3]]"#
    );
    assert_eq!(shell_quote("a1:ship:00000002"), "a1:ship:00000002");
    assert_eq!(shell_quote("a plan"), "'a plan'");
    assert_eq!(shell_quote("it's"), r#"'it'"'"'s'"#);
    assert_eq!(shell_quote(""), "''");
    assert_eq!(preview("short", 10), "short");
    assert_eq!(
        preview("a long text", 6),
        "a long [preview truncated; read the current goal]"
    );
    assert_eq!(hour_and_minute(0), "00:00 UTC");
    assert_eq!(hour_and_minute(1_794_740_016_000), "10:53 UTC");
}
