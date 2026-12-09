#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use super::routes::{as_sent, revision};
use super::runner::tick;
use super::*;

#[tokio::test]
async fn a_refused_janitor_book_still_gives_each_keeper_its_pass() {
    let place = crate::unkept::at_the_port::place("janitor-passes");
    let app = place.app().await;
    place.refuse_reads("janitors");
    tick(&app).await;
    // Quota and labels do their work beside the tick. Wait for their actual reports.
    let lines = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let lines = place.said.lock().unwrap().clone();
            if lines.len() >= 4 {
                break lines;
            }
            place.notice.notified().await;
        }
    })
    .await
    .expect("each obligation reports the refusal");
    let mut kinds = Vec::new();
    for line in &lines {
        let (kind, why) = line
            .strip_prefix("clarp-host: the records of the kind ")
            .unwrap()
            .split_once(" could not be read: ")
            .unwrap();
        assert!(why.ends_with("storage failed: read refused here"));
        kinds.push(kind);
    }
    kinds.sort_unstable();
    assert_eq!(
        kinds,
        ["audio-facts", "janitors", "label-auditor", "quota-monitor"]
    );
}

#[test]
fn a_revision_is_read_as_the_python_host_reads_it() {
    let read = |said: Value| revision(Some(&said));
    assert_eq!(read(json!(3)), Ok(json!(3)));
    assert_eq!(read(json!("3")), Ok(json!(3)));
    assert_eq!(read(json!(" 12 ")), Ok(json!(12)));
    assert_eq!(read(json!(3.0)), Ok(json!(3)));
    assert_eq!(
        read(json!(3.5)),
        Err("expected_revision must be a positive integer")
    );
    assert_eq!(
        read(json!(0)),
        Err("expected_revision must be a positive integer")
    );
    assert_eq!(
        read(json!(-2)),
        Err("expected_revision must be a positive integer")
    );
    assert_eq!(
        read(json!(true)),
        Err("expected_revision must be an integer")
    );
    assert_eq!(read(json!("three")), Err("expected_revision is required"));
    assert_eq!(read(json!("3.5")), Err("expected_revision is required"));
    assert_eq!(read(json!(null)), Err("expected_revision is required"));
    assert_eq!(read(json!([3])), Err("expected_revision is required"));
    assert_eq!(revision(None), Err("expected_revision is required"));
}

#[test]
fn a_change_of_the_book_is_shown_only_once_it_is_kept() {
    let run = |write: Result<(), &'static str>| {
        let said = std::cell::RefCell::new(Vec::new());
        let written = async {
            said.borrow_mut().push("written");
            write
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let done =
            runtime.block_on(kept_then_shown(written, || said.borrow_mut().push("shown")));
        (done, said.into_inner())
    };
    // Kept, then shown.
    assert_eq!(run(Ok(())), (Ok(()), vec!["written", "shown"]));
    // A write that fails shows nothing, and says why.
    assert_eq!(run(Err("full")), (Err("full"), vec!["written"]));
}

#[test]
fn a_janitor_goes_out_with_both_sides_of_its_scope() {
    let own = as_sent(json!({ "session": "clarp-goal-keeper", "scope": {} }));
    assert_eq!(
        own["scope"],
        json!({ "agent_ids": [], "exclude_agent_ids": [] })
    );
    let set = as_sent(json!({ "scope": { "agent_ids": ["a"], "exclude_agent_ids": ["b"] } }));
    assert_eq!(
        set["scope"],
        json!({ "agent_ids": ["a"], "exclude_agent_ids": ["b"] })
    );
}
