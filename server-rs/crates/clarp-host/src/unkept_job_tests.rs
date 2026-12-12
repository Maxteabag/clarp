use super::*;

#[tokio::test]
async fn computer_job_ownership_survives_concurrent_registration_and_failed_writes() {
    use clarp_kernel::jobs::{JobCommand, Worker};
    let place = place("computer-job-write");
    let register = |id: &str| JobCommand::Register {
        id: id.into(),
        queued: true,
        kind: "portrait".into(),
        title: "Portrait".into(),
        detail: String::new(),
        worker: Worker::none(),
        restart_cancelled: true,
        started_trace_id: String::new(),
        heartbeat_timeout_ms: None,
        metadata: serde_json::json!({}),
    };
    let fleet = &place.fleet;
    let mut events = place.hub.subscribe(None).1;
    *place.refused.lock().unwrap() = Some(fleet::shelf("computer-jobs"));
    assert!(
        fleet
            .change_computer_job(register("picture"))
            .await
            .is_err()
    );
    assert!(fleet.computer_jobs().await.unwrap().is_empty());
    assert!(events.try_recv().is_err());
    *place.refused.lock().unwrap() = None;
    let registered = fleet
        .change_computer_job(register("picture"))
        .await
        .unwrap()
        .unwrap()
        .job
        .unwrap();
    let event: serde_json::Value = serde_json::from_str(&events.try_recv().unwrap().json).unwrap();
    assert_eq!(event["type"], "background-job-updated");
    assert_eq!(event["job_id"], "picture");
    assert_eq!(event["job"]["computer_id"], "fixture-computer");
    assert_eq!(event["change_revision"], registered.revision);
    let claim = |id: &str| fleet.claim_job(id.into(), "agent-fixture".into());
    assert_eq!(
        claim("picture").await.unwrap(),
        Err(fleet::JobOwner::Computer)
    );
    assert!(claim("agent-work").await.unwrap().is_ok());
    assert_eq!(
        fleet
            .change_computer_job(register("agent-work"))
            .await
            .unwrap(),
        Err(fleet::ComputerJobRefusal::AgentOwned {
            id: "agent-work".into(),
            agent_id: "agent-fixture".into()
        })
    );
    assert_eq!(
        fleet
            .claim_job("agent-work".into(), "other".into())
            .await
            .unwrap(),
        Err(fleet::JobOwner::Agent("agent-fixture".into()))
    );
    assert_eq!(
        fleet
            .change_computer_job(register("claude-task:missing"))
            .await
            .unwrap(),
        Err(fleet::ComputerJobRefusal::Kernel(
            clarp_kernel::jobs::JobRefusal::ReservedId
        ))
    );
    assert_eq!(
        fleet
            .change_computer_job(JobCommand::SetLog {
                id: "picture".into(),
                generation: 1,
                path: "relative.log".into(),
                worker_cwd: String::new()
            })
            .await
            .unwrap(),
        Err(fleet::ComputerJobRefusal::Kernel(
            clarp_kernel::jobs::JobRefusal::LogPathNotAbsolute("relative.log".into())
        ))
    );
    let (agent, computer) = tokio::join!(
        claim("simultaneous"),
        fleet.change_computer_job(register("simultaneous"))
    );
    assert_ne!(agent.unwrap().is_ok(), computer.unwrap().is_ok());
    *place.refused.lock().unwrap() = Some(fleet::shelf("computer-jobs"));
    let cancel = JobCommand::Cancel {
        id: "picture".into(),
        expected_generation: Some(1),
        reason: "user_cancelled".into(),
    };
    assert!(fleet.change_computer_job(cancel.clone()).await.is_err());
    let unchanged = fleet.computer_job("picture".into()).await.unwrap().unwrap();
    assert_eq!(unchanged.job, registered);
    assert_eq!(unchanged.timeline.len(), 1);
    *place.refused.lock().unwrap() = None;
    let ended = fleet
        .change_computer_job(cancel)
        .await
        .unwrap()
        .unwrap()
        .job
        .unwrap();
    assert!(ended.status.is_terminal());
    let restarted = fleet
        .change_computer_job(register("picture"))
        .await
        .unwrap()
        .unwrap()
        .job
        .unwrap();
    assert_eq!(restarted.generation, 2);
    assert_eq!(
        fleet
            .computer_job("picture".into())
            .await
            .unwrap()
            .unwrap()
            .timeline
            .len(),
        3
    );
}

#[tokio::test]
async fn computer_job_corruption_preserves_originals_until_registration_succeeds() {
    use clarp_kernel::jobs::{JobCommand, Worker};
    let table = fleet::shelf("computer-jobs");
    assert!(seeded_place("no-list", |_| {}, Some(format!("list:{table}"))).is_err());
    let place = seeded_place(
        "bad-jobs",
        |store| {
            for key in ["private-one", "private-two"] {
                store.put(&table, key, b"private-corrupt-bytes").unwrap();
            }
        },
        None,
    )
    .unwrap();
    let fleet = &place.fleet;
    assert!(fleet.computer_jobs().await.unwrap().is_empty());
    // Each is moved aside by the start's walk, and said by its key (`kept.rs`).
    let aside = |key: &str| {
        format!(
            "clarp-host: a record of the kind computer-jobs could not be read and is set aside as {key}.unreadable: its desk starts without it"
        )
    };
    assert_eq!(
        place.said.lock().unwrap().as_slice(),
        [aside("private-one"), aside("private-two")]
    );
    assert!(
        fleet
            .claim_job("private-one".into(), "agent".into())
            .await
            .unwrap()
            .is_err()
    );
    let register = JobCommand::Register {
        id: "private-one".into(),
        kind: "picture".into(),
        title: "Picture".into(),
        queued: true,
        worker: Worker::none(),
        metadata: serde_json::json!({}),
        detail: String::new(),
        started_trace_id: String::new(),
        restart_cancelled: true,
        heartbeat_timeout_ms: None,
    };
    *place.refused.lock().unwrap() = Some(table);
    assert!(fleet.change_computer_job(register.clone()).await.is_err());
    assert_eq!(place.said.lock().unwrap().len(), 2);
    // Moved aside whole, never lost: both copies stand, counted, and no desk reads them.
    assert_eq!(fleet.left_out().counts().get("computer-jobs"), Some(&2));
    let copy = fleet.kept("computer-jobs", "private-one.unreadable".into());
    assert_eq!(copy.await.unwrap(), None);
    *place.refused.lock().unwrap() = None;
    fleet.change_computer_job(register).await.unwrap().unwrap();
    assert_eq!(
        place.said.lock().unwrap()[2],
        "clarp-host: registration replaced an unreadable computer job record"
    );
    assert_eq!(fleet.computer_jobs().await.unwrap().len(), 1);
    // The copies stand beside the registered job, counted until somebody removes them.
    assert_eq!(fleet.left_out().counts().get("computer-jobs"), Some(&2));
}

#[tokio::test]
async fn computer_job_producers_wake_only_after_their_generation_ends_on_disk() {
    use clarp_kernel::jobs::{JobCommand, Worker};
    use futures_util::FutureExt;

    let place = place("watch-computer-job");
    let fleet = &place.fleet;
    let id = "watched";
    let register = |token: &str| JobCommand::Register {
        id: id.into(),
        kind: "portrait".into(),
        title: "Picture".into(),
        queued: false,
        worker: Worker {
            pid: 17,
            start_token: token.into(),
        },
        metadata: serde_json::json!({}),
        detail: String::new(),
        started_trace_id: String::new(),
        restart_cancelled: true,
        heartbeat_timeout_ms: None,
    };
    let wait = |generation| fleet.wait_computer_job_end(id.into(), generation);
    let limit = std::time::Duration::from_secs(2);
    tokio::time::timeout(limit, wait(1)).await.unwrap().unwrap(); // no such id
    fleet
        .change_computer_job(register("first"))
        .await
        .unwrap()
        .unwrap();
    let mut old = Box::pin(wait(1));
    let mut another = Box::pin(wait(1));
    assert!(old.as_mut().now_or_never().is_none());
    assert!(another.as_mut().now_or_never().is_none());
    fleet
        .change_computer_job(JobCommand::Progress {
            id: id.into(),
            generation: 1,
            text: "working".into(),
        })
        .await
        .unwrap()
        .unwrap();
    let cancel = |generation| JobCommand::Cancel {
        id: id.into(),
        expected_generation: Some(generation),
        reason: "user_cancelled".into(),
    };
    fleet.change_computer_job(cancel(2)).await.unwrap().unwrap();
    *place.refused.lock().unwrap() = Some(fleet::shelf("computer-jobs"));
    assert!(fleet.change_computer_job(cancel(1)).await.is_err());
    assert!(old.as_mut().now_or_never().is_none());
    *place.refused.lock().unwrap() = None;
    fleet
        .change_computer_job(register("second"))
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(limit, old).await.unwrap().unwrap();
    tokio::time::timeout(limit, another).await.unwrap().unwrap();
    tokio::time::timeout(limit, wait(1)).await.unwrap().unwrap(); // already superseded
    let mut current = Box::pin(wait(2));
    assert!(current.as_mut().now_or_never().is_none());
    fleet.change_computer_job(cancel(2)).await.unwrap().unwrap();
    tokio::time::timeout(limit, current).await.unwrap().unwrap();
    tokio::time::timeout(limit, wait(2)).await.unwrap().unwrap(); // already terminal
    fleet
        .change_computer_job(register("third"))
        .await
        .unwrap()
        .unwrap();
    let mut finished = Box::pin(wait(3));
    assert!(finished.as_mut().now_or_never().is_none());
    fleet
        .change_computer_job(JobCommand::Finish {
            id: id.into(),
            generation: 3,
            worker: Worker {
                pid: 17,
                start_token: "third".into(),
            },
            failed: None,
        })
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(limit, finished)
        .await
        .unwrap()
        .unwrap();
}
