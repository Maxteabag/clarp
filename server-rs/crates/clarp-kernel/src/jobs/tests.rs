use super::*;

/// A book that is driven the way the actor drives it: decide, write, apply.
struct Driven {
    book: JobBook,
    written: Vec<JobRecord>,
    now_ms: i64,
    revision: u64,
}

impl Driven {
    fn new() -> Self {
        Self {
            book: JobBook::new(),
            written: Vec::new(),
            now_ms: 1_000,
            revision: 0,
        }
    }

    fn run(&mut self, command: JobCommand) -> JobChange {
        self.now_ms += 10;
        self.revision += 1;
        let change = self
            .book
            .decide(command, self.now_ms, self.revision)
            .unwrap();
        if let Some(record) = &change.record {
            self.written.push(record.clone());
            self.book.apply(record);
        }
        if let Some(beat) = &change.beat {
            self.book.beat(beat);
        }
        // What is in the log rebuilds the book, but for the signs of life.
        let mut rebuilt = JobBook::new();
        for record in &self.written {
            rebuilt.apply(record);
        }
        let plain = |book: &JobBook| {
            book.jobs()
                .map(|job| {
                    let mut job = job.clone();
                    job.heartbeat_at_ms = None;
                    job.heartbeat_source.clear();
                    job.worker = Worker::none();
                    job
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(plain(&rebuilt), plain(&self.book));
        change
    }

    fn register(&mut self, id: &str, worker: &Worker) -> JobChange {
        self.run(JobCommand::Register {
            queued: false,
            id: id.to_string(),
            kind: "build".to_string(),
            title: "Build the thing".to_string(),
            detail: String::new(),
            worker: worker.clone(),
            restart_cancelled: false,
            started_trace_id: "trace-1".to_string(),
            heartbeat_timeout_ms: None,
            metadata: Value::Null,
        })
    }
}

fn worker(pid: u32, token: &str) -> Worker {
    Worker {
        pid,
        start_token: token.to_string(),
    }
}

#[test]
fn a_handle_names_a_run_and_a_bare_id_names_the_first() {
    assert_eq!(parse_handle("bg1:3:build-a"), ("build-a".to_string(), 3));
    assert_eq!(
        parse_handle("bg1:1:with:colons"),
        ("with:colons".to_string(), 1)
    );
    assert_eq!(parse_handle("build-a"), ("build-a".to_string(), 1));
    assert_eq!(
        parse_handle("bg1:x:build-a"),
        ("bg1:x:build-a".to_string(), 1)
    );
    assert_eq!(parse_handle("bg1:2:"), ("bg1:2:".to_string(), 1));
}

#[test]
fn a_worker_registers_reports_and_finishes_its_run() {
    let mut d = Driven::new();
    let w = worker(4_242, "t-1");
    let job = d.register("build-a", &w).job.unwrap();
    assert_eq!(
        (job.handle().as_str(), job.status, job.generation),
        ("bg1:1:build-a", JobStatus::Running, 1)
    );
    assert_eq!(job.heartbeat_source, "worker_registration");
    // It says how far it is: one line, kept short, and a line of the timeline.
    let progress = d.run(JobCommand::Progress {
        id: "build-a".to_string(),
        generation: 1,
        text: "  tests\n3/10 ".to_string(),
    });
    assert_eq!(progress.job.unwrap().progress_text, "tests 3/10");
    assert_eq!(d.written.last().unwrap().note, "tests 3/10");
    // It names its log: kept, and not a line of the timeline.
    let log = d.run(JobCommand::SetLog {
        id: "build-a".to_string(),
        generation: 1,
        path: "/var/tmp/build.log".to_string(),
        worker_cwd: "relative".to_string(),
    });
    let logged = log.job.unwrap();
    assert_eq!(
        (logged.log_path.as_str(), logged.worker_cwd.as_str()),
        ("/var/tmp/build.log", "")
    );
    assert!(!d.written.last().unwrap().timeline);
    assert_eq!(
        d.book.decide(
            JobCommand::SetLog {
                id: "build-a".to_string(),
                generation: 1,
                path: "build.log".to_string(),
                worker_cwd: String::new()
            },
            1,
            1
        ),
        Err(JobRefusal::LogPathNotAbsolute("build.log".to_string()))
    );
    // A heartbeat is noted and not written.
    let before = d.written.len();
    let beat = d.run(JobCommand::Heartbeat {
        id: "build-a".to_string(),
        generation: Some(1),
        worker: w.clone(),
        source: "worker_heartbeat".to_string(),
    });
    assert!(beat.record.is_none() && beat.beat.is_some());
    assert_eq!(d.written.len(), before);
    assert_eq!(
        d.book.get("build-a").unwrap().heartbeat_source,
        "worker_heartbeat"
    );
    // It finishes.
    let done = d.run(JobCommand::Finish {
        id: "build-a".to_string(),
        generation: 1,
        worker: w.clone(),
        failed: None,
    });
    let done = done.job.unwrap();
    assert_eq!(done.status, JobStatus::Succeeded);
    assert_eq!(done.terminal_at_ms, Some(d.now_ms));
    // What is over stays as it ended.
    let again = d.run(JobCommand::Finish {
        id: "build-a".to_string(),
        generation: 1,
        worker: w,
        failed: Some("too late".to_string()),
    });
    assert!(again.record.is_none());
    assert_eq!(again.job.unwrap().status, JobStatus::Succeeded);
}

#[test]
fn what_another_run_or_another_process_reports_changes_nothing() {
    let mut d = Driven::new();
    let w = worker(100, "t-1");
    d.register("watch", &w);
    let stranger = worker(200, "t-9");
    for command in [
        JobCommand::Finish {
            id: "watch".to_string(),
            generation: 2,
            worker: w.clone(),
            failed: None,
        },
        JobCommand::Finish {
            id: "watch".to_string(),
            generation: 1,
            worker: stranger.clone(),
            failed: None,
        },
        JobCommand::Heartbeat {
            id: "watch".to_string(),
            generation: Some(1),
            worker: worker(100, "t-other"),
            source: "worker_heartbeat".to_string(),
        },
        JobCommand::Progress {
            id: "watch".to_string(),
            generation: 7,
            text: "x".to_string(),
        },
    ] {
        let change = d.run(command);
        assert!(change.record.is_none() && change.beat.is_none() && change.job.is_none());
    }
    assert_eq!(d.book.get("watch").unwrap().status, JobStatus::Running);
    // A job nobody is named for takes a report from whoever knows its run.
    d.register("anyone", &Worker::none());
    let done = d.run(JobCommand::Finish {
        id: "anyone".to_string(),
        generation: 1,
        worker: stranger,
        failed: Some("exit 3".to_string()),
    });
    let done = done.job.unwrap();
    assert_eq!(
        (done.status, done.terminal_reason.as_str()),
        (JobStatus::Failed, "exit 3")
    );
}

#[test]
fn an_id_is_used_again_as_a_new_run_with_a_clean_record() {
    let mut d = Driven::new();
    let first = worker(100, "t-1");
    d.register("portrait", &first);
    d.run(JobCommand::Progress {
        id: "portrait".to_string(),
        generation: 1,
        text: "half".to_string(),
    });
    // The same run says again that it is there: nothing is reset.
    let same = d.register("portrait", &first).job.unwrap();
    assert_eq!((same.generation, same.progress_text.as_str()), (1, "half"));
    // Another process registers the id: a new run, and the old one is fenced out.
    let second = worker(300, "t-2");
    let next = d.register("portrait", &second).job.unwrap();
    assert_eq!(
        (next.generation, next.progress_text.as_str(), next.status),
        (2, "", JobStatus::Running)
    );
    let late = d.run(JobCommand::Finish {
        id: "portrait".to_string(),
        generation: 1,
        worker: first,
        failed: None,
    });
    assert!(
        late.job.is_none(),
        "the first run no longer speaks for the job"
    );
    // A run that ended starts the count again too.
    d.run(JobCommand::Finish {
        id: "portrait".to_string(),
        generation: 2,
        worker: second.clone(),
        failed: None,
    });
    assert_eq!(d.register("portrait", &second).job.unwrap().generation, 3);
    assert_eq!(
        d.book.decide(
            JobCommand::Register {
                queued: false,
                id: "claude-task:7".to_string(),
                kind: String::new(),
                title: String::new(),
                detail: String::new(),
                worker: Worker::none(),
                restart_cancelled: false,
                started_trace_id: String::new(),
                heartbeat_timeout_ms: None,
                metadata: Value::Null
            },
            1,
            1
        ),
        Err(JobRefusal::ReservedId)
    );
}

#[test]
fn a_cancel_ends_the_run_it_names_and_cancelled_stays_cancelled() {
    let mut d = Driven::new();
    let w = worker(100, "t-1");
    d.register("job", &w);
    let wrong = d.run(JobCommand::Cancel {
        id: "job".to_string(),
        expected_generation: Some(4),
        reason: "user_cancelled".to_string(),
    });
    assert!(wrong.generation_mismatch && wrong.record.is_none());
    let cancelled = d.run(JobCommand::Cancel {
        id: "job".to_string(),
        expected_generation: Some(1),
        reason: "owner_cancelled".to_string(),
    });
    let job = cancelled.job.unwrap();
    assert_eq!(
        (
            job.status,
            job.terminal_reason.as_str(),
            job.cancelled_at_ms
        ),
        (JobStatus::Cancelled, "owner_cancelled", Some(d.now_ms))
    );
    // Saying it again changes nothing, and neither does the worker registering again.
    assert!(
        d.run(JobCommand::Cancel {
            id: "job".to_string(),
            expected_generation: Some(1),
            reason: "again".to_string()
        })
        .record
        .is_none()
    );
    let still = d.register("job", &w);
    assert!(still.record.is_none());
    assert_eq!(still.job.unwrap().status, JobStatus::Cancelled);
    // Until it is restarted on purpose: then it is a new run.
    let restarted = d.run(JobCommand::Register {
        queued: false,
        id: "job".to_string(),
        kind: "build".to_string(),
        title: "Again".to_string(),
        detail: String::new(),
        worker: w,
        restart_cancelled: true,
        started_trace_id: String::new(),
        heartbeat_timeout_ms: Some(5),
        metadata: Value::Null,
    });
    let job = restarted.job.unwrap();
    assert_eq!((job.status, job.generation), (JobStatus::Running, 2));
    assert_eq!(job.cancelled_at_ms, None);
    assert_eq!(
        job.heartbeat_timeout_ms, 30_000,
        "a timeout is at least half a minute"
    );
    assert!(
        d.run(JobCommand::Cancel {
            id: "nobody".to_string(),
            expected_generation: None,
            reason: String::new()
        })
        .job
        .is_none()
    );
}

#[test]
fn a_job_nobody_runs_any_more_is_lost_and_says_which_way() {
    let mut d = Driven::new();
    d.register("named", &worker(100, "t-1"));
    d.register("unnamed", &Worker::none());
    let minute = 60_000;
    let (stale, lost) = (15 * minute, 30 * minute);
    let gone = |_: &Worker| false;
    let there = |_: &Worker| true;
    // Its process is gone: lost at once, whatever its heartbeat says.
    let todo = d.book.overdue(d.now_ms + 1, stale, lost, &gone);
    assert_eq!(
        todo,
        vec![JobCommand::Lose {
            id: "named".to_string(),
            reason: "worker_vanished".to_string(),
            note: String::new()
        }]
    );
    // Its process is there and silent past its timeout: expired.
    let late = d.now_ms + DEFAULT_HEARTBEAT_TIMEOUT_MS + 1_000;
    assert!(
        d.book
            .overdue(late, stale, lost, &there)
            .contains(&JobCommand::Lose {
                id: "named".to_string(),
                reason: "heartbeat_expired".to_string(),
                note: String::new()
            })
    );
    // Nobody to ask: a remark first, then lost. (Its own timeout here is longer.)
    d.run(JobCommand::Register {
        queued: false,
        id: "slow".to_string(),
        kind: "watch".to_string(),
        title: "Slow".to_string(),
        detail: String::new(),
        worker: Worker::none(),
        restart_cancelled: false,
        started_trace_id: String::new(),
        heartbeat_timeout_ms: Some(2 * 60 * minute),
        metadata: Value::Null,
    });
    let at = d.now_ms + stale + 1_000;
    assert!(
        d.book
            .overdue(at, stale, lost, &there)
            .contains(&JobCommand::Note {
                id: "slow".to_string(),
                note: "reconcile: heartbeat stale".to_string()
            })
    );
    // The remark is made once.
    d.run(JobCommand::Note {
        id: "slow".to_string(),
        note: STALE_NOTE.to_string(),
    });
    assert!(
        !d.book
            .overdue(at, stale, lost, &there)
            .iter()
            .any(|command| matches!(command, JobCommand::Note { .. }))
    );
    let at = d.now_ms + lost + 1_000;
    assert!(
        d.book
            .overdue(at, stale, lost, &there)
            .contains(&JobCommand::Lose {
                id: "slow".to_string(),
                reason: "heartbeat_lost".to_string(),
                note: "reconcile: heartbeat lost".to_string()
            })
    );
    // Losing it is a change like any other, and a lost job is not lost twice.
    let lost_job = d
        .run(JobCommand::Lose {
            id: "slow".to_string(),
            reason: "heartbeat_lost".to_string(),
            note: "reconcile: heartbeat lost".to_string(),
        })
        .job
        .unwrap();
    assert_eq!(
        (lost_job.status, lost_job.terminal_reason.as_str()),
        (JobStatus::Failed, "heartbeat_lost")
    );
    assert!(LOST_REASONS.contains(&lost_job.terminal_reason.as_str()));
    assert!(
        !d.book
            .overdue(at + lost, stale, lost, &there)
            .iter()
            .any(|command| matches!(command, JobCommand::Lose { id, .. } if id == "slow"))
    );
    // A Host that comes back has heard from every running job at that moment.
    d.book.heard_at(late);
    assert!(d.book.overdue(late + 1, stale, lost, &there).is_empty());
}
