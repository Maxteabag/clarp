use std::path::PathBuf;

use super::*;

fn spec(prompt: &str) -> TurnSpec {
    TurnSpec {
        agent_id: "a1".into(),
        session: "nova".into(),
        turn: 3,
        attempt: 1,
        trace_id: None,
        takeover: None,
        cwd: PathBuf::from("/work"),
        prompt: prompt.into(),
        backend_session: Some("conv-1".into()),
        new_session: None,
        model: Some("gemini-x".into()),
        effort: Some("HIGH".into()),
        identity: None,
        told: None,
    }
}

#[test]
fn a_turn_is_launched_through_the_driver_with_its_order_on_standard_input() {
    let launch = AgyAcp::with_program("/opt/agy").launch(&spec("look at /d/uploads/s/a.png"));
    assert_eq!(launch.program, "clarp-shim");
    assert_eq!(launch.args, [shared::DRIVER, "/opt/agy"]);
    assert_eq!(launch.before_stop, Some(("SIGUSR1", STOP_GRACE_MS)));
    let order = Order::from_json(&serde_json::from_slice(&launch.stdin).unwrap());
    assert_eq!(order.session, "conv-1");
    assert_eq!(order.cwd, "/work");
    assert_eq!(order.effort, "high");
    assert_eq!(order.attachments, ["/d/uploads/s/a.png"]);
    assert_eq!(
        order.headed, order.prompt,
        "no head without what the Host tells"
    );
    // A primed plain text turn also emits no `[voice-mode]` head and empty append.
    let mut primed_spec = spec("plain turn 2");
    primed_spec.told = Some(told::Turn {
        persona: "Nova".into(),
        include_guidance: false,
        include_whose: false,
        ..told::Turn::default()
    });
    let primed_order = super::order(&primed_spec);
    assert_eq!(primed_order.headed, "plain turn 2");
    assert!(primed_order.append.is_empty());
    assert!(AgyAcp::new().message_most().is_none());
    assert_eq!(AgyAcp::new().runs_through(), Some("agy"));
}

#[test]
fn attached_files_are_the_uploads_of_a_kind_that_goes_as_more_than_a_path() {
    let prompt = "see (/d/uploads/s/a.png), /d/uploads/s/b.PDF. and /d/uploads/s/c.txt \
                  /home/x/d.png `/d/uploads/s/e.mp3` /d/uploads/s/a.png /d/uploads/../f.png";
    assert_eq!(
        attached(prompt),
        [
            "/d/uploads/s/a.png",
            "/d/uploads/s/b.PDF",
            "/d/uploads/s/e.mp3"
        ]
    );
}

/// A janitor asks ACP in its own scratch home and without tool permission.
#[test]
fn an_isolated_question_uses_the_read_only_acp_driver() {
    let reading = Reading {
        instructions: "Keep the books.".to_string(),
        asked: "GOAL AS RECORDED: ...".to_string(),
        schema: r#"{"type":"object"}"#.to_string(),
        model: Some("gemini-4-hydrogen-low".to_string()),
        effort: None,
    };
    let acp = AgyAcp::with_program("/opt/agy");
    let reads = acp.reads(&reading).unwrap();
    assert_eq!(reads.launch.program, "clarp-shim");
    assert_eq!(
        reads.launch.args,
        [shared::DRIVER, "/opt/agy", shared::READ_ONLY]
    );
    let order = Order::from_json(&serde_json::from_slice(&reads.launch.stdin).unwrap());
    assert_eq!(order.model, "gemini-4-hydrogen-low");
    assert!(order.session.is_empty());
    assert!(order.prompt.contains(&reading.schema));
    assert!(acp.own_home().is_some());
}
