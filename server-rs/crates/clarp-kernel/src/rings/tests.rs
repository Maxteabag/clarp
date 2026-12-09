#![allow(clippy::unwrap_used, clippy::expect_used)]

use crate::calls::{self, Calls};

use super::*;

fn theo() -> Caller {
    Caller {
        session: "theo-97e5".to_string(),
        persona: "Theo".to_string(),
        agent_id: "a-theo".to_string(),
        muted: false,
        can_call: true,
    }
}

fn asked<'a>(conversation_mode: &'a Value, opening_mode: Option<&'a Value>) -> Asked<'a> {
    Asked {
        turn_agent_id: "a-theo",
        agent: "",
        reason: "A leak",
        opening_line: "Shall I look?",
        conversation_mode,
        event_context: &Value::Null,
        opening_mode,
    }
}

/// A Host with no profile and no phone that holds a live call.
struct Bare;

impl Profiles for Bare {
    fn profile(&self, _: &str) -> Option<String> {
        None
    }

    fn file(&self, _: &str, _: &str) -> Option<Vec<u8>> {
        None
    }

    fn takes_calls(&self, _: &str) -> Result<Option<String>, Refused> {
        Ok(None)
    }
}

fn world<'a>(device_ok: &'a dyn Fn(&str) -> bool) -> World<'a> {
    World {
        profiles: &Bare,
        android: &[],
        opening: None,
        can_push_android: false,
        device_ok,
        host_id: "host-1",
        has_key: false,
        runs_tools: false,
        live_model: crate::live_call::LIVE_MODEL_DEFAULT,
        live_model_min_client: &[],
    }
}

fn placed(admission: Admission) -> Admitted {
    match admission {
        Admission::Place(admitted) => admitted,
        Admission::Again(answer) => panic!("{answer}"),
    }
}

#[test]
fn a_ring_that_listens_first_is_refused_with_the_way_to_ring_instead() {
    let known = |agent_id: &str| (agent_id == "a-theo").then(theo);
    let people = People {
        roster: &[],
        known: &known,
    };
    let anyone = |_: &str| true;
    let world = world(&anyone);
    let mut rings = Rings::default();
    let mut out = Effects::default();
    let listens = json!("listen_first");
    let refused = rings
        .admit(
            &asked(&Value::Null, Some(&listens)),
            people,
            &world,
            1_000,
            &mut out,
        )
        .unwrap_err();
    assert_eq!(refused.status, 409);
    let said = refused.body["error"].as_str().unwrap();
    assert!(said.ends_with("ring with opening_mode say"), "{said}");
    // It is in the trail, and nothing rings.
    assert_eq!(out.audited.len(), 1);
    assert!(rings.ringing().is_none() && out.events.is_empty());
    // The same ring with its line said is placed.
    let say = json!("say");
    let admitted = rings
        .admit(
            &asked(&json!("classic"), Some(&say)),
            people,
            &world,
            1_000,
            &mut out,
        )
        .unwrap();
    let ring = rings.place(placed(admitted), "", "1", 1_000, &mut out);
    assert_eq!(rings.ringing(), Some(&ring));
    assert_eq!(ring.expires_at, 1_000 + RING_MS);
}

#[test]
fn a_ring_is_pushed_as_a_call_only_to_a_phone_that_is_still_paired() {
    let known = |agent_id: &str| (agent_id == "a-theo").then(theo);
    let people = People {
        roster: &[],
        known: &known,
    };
    let paired = |phone: &str| phone == "device_a";
    let world = world(&paired);
    let mut rings = Rings::default();
    let mut out = Effects::default();
    for phone in ["device_a", "device_gone", "administrator"] {
        let token = (&*"ab".repeat(32), "", &Value::Null);
        rings.voip_token(phone, token, 500, &mut out).unwrap();
    }
    let admitted = rings.admit(&asked(&Value::Null, None), people, &world, 1_000, &mut out);
    let ring = rings.place(placed(admitted.unwrap()), "", "1", 1_000, &mut out);
    // The ring is for every phone that left a token for calls; it is pushed as a call
    // only to the phone that is still paired with all rights, and a token once.
    let theirs = rings.sent(&ring, "ring", &world).voip.unwrap();
    assert_eq!(theirs, ["device_a", "device_gone", "administrator"]);
    let its_token = (
        "device_a".to_string(),
        "ab".repeat(32),
        "production".to_string(),
    );
    assert_eq!(rings.rung_as_calls(&ring, &world), [its_token]);
    assert_eq!(
        rings.call_token("device_a"),
        Some((&*"ab".repeat(32), "production"))
    );
    assert_eq!(rings.call_token("device_none"), None);
    // An alert follows where no call push reached a phone, and never for a live ring.
    assert_eq!(rings.alerted(&ring, 0), Some(Vec::new()));
    assert_eq!(rings.alerted(&ring, 1), None);
    assert!(alert_follows("", 0) && !alert_follows("", 2));
    assert!(!alert_follows("agent_live_v1", 0));
}

#[test]
fn only_the_original_paired_voip_device_can_answer_during_the_grace() {
    let known = |id: &str| (id == "a-theo").then(theo);
    let roster = [Contact {
        session: "theo-97e5".into(),
        agent_id: "a-theo".into(),
        persona: "Theo".into(),
        helper: false,
    }];
    let people = People {
        roster: &roster,
        known: &known,
    };
    let paired = |_: &str| true;
    let phones = world(&paired);
    let mut rings = Rings::default();
    let mut out = Effects::default();
    let at = 1_000;
    rings
        .voip_token(
            "device_original",
            (&*"ab".repeat(32), "", &Value::Null),
            at,
            &mut out,
        )
        .unwrap();
    let admitted = placed(
        rings
            .admit(&asked(&Value::Null, None), people, &phones, at, &mut out)
            .unwrap(),
    );
    let admitted = rings.for_voip(admitted, &phones);
    let ring = rings.place(admitted, "", "grace-fixture", at, &mut out);
    assert_eq!(ring.expires_at, at + ANSWER_GRACE_MS);
    assert!(ring.told(at).get("_answer_devices").is_none());
    // A device registering while a ring is in flight gets no grace for it.
    rings
        .voip_token(
            "device_new",
            (&*"cd".repeat(32), "", &Value::Null),
            at + 1,
            &mut out,
        )
        .unwrap();
    let mut expired = rings.clone();
    assert!(rings.timer(at + RING_MS + 1, &mut out).is_empty());
    let mut calls = Calls::default();
    let ask = |rings: &mut Rings,
               calls: &mut Calls,
               principal,
               request,
               now_ms,
               phones: &World<'_>| {
        rings.answer(
            calls,
            &Answer {
                principal,
                ring_id: &ring.ring_id,
                conversation_mode: &Value::Null,
                opening_mode: None,
                request_id: &json!(request),
                client_nonce: &json!("fixture-nonce"),
                client: None,
            },
            Given {
                roster: &roster,
                new_id: "answer-fixture",
                minted: Minted {
                    call: "call",
                    attempt: "attempt",
                    nonce: "nonce",
                    ticket: "ticket",
                },
            },
            phones,
            calls::At {
                now_ms,
                host_id: "host-1",
            },
            (&mut Effects::default(), &mut calls::Effects::default()),
        )
    };
    let denied = ask(
        &mut rings,
        &mut calls,
        "device_new",
        "new-1",
        at + RING_MS + 1,
        &phones,
    )
    .unwrap_err();
    assert_eq!(
        (denied.status, &denied.body["error"]),
        (403, &json!("ring_not_for_device"))
    );
    let revoked = |device: &str| device != "device_original";
    let revoked_world = world(&revoked);
    let denied = ask(
        &mut rings,
        &mut calls,
        "device_original",
        "original-1",
        at + RING_MS + 1,
        &revoked_world,
    )
    .unwrap_err();
    assert_eq!(
        (denied.status, &denied.body["error"]),
        (403, &json!("ring_not_for_device"))
    );

    let answered = ask(
        &mut rings,
        &mut calls,
        "device_original",
        "original-1",
        at + RING_MS + 1,
        &phones,
    )
    .unwrap();
    assert_eq!(answered["ring"]["answered_by"], "device_original");
    assert!(answered["ring"].get("_answer_receipts").is_none());
    let stored = serde_json::to_vec(rings.rings()).unwrap();
    let mut restarted = Rings::kept(
        serde_json::from_slice(&stored).unwrap(),
        vec![],
        &json!({}),
        vec![],
    );
    let retry = ask(
        &mut restarted,
        &mut calls,
        "device_original",
        "original-1",
        at + RING_MS + 500,
        &phones,
    )
    .unwrap();
    assert_eq!(answered, retry);
    let denied = ask(
        &mut restarted,
        &mut calls,
        "device_new",
        "new-2",
        at + RING_MS + 500,
        &phones,
    )
    .unwrap_err();
    assert_eq!(
        (denied.status, &denied.body["error"]),
        (409, &json!("ring_answered_elsewhere"))
    );
    let denied = ask(
        &mut expired,
        &mut calls,
        "device_original",
        "expired-1",
        at + ANSWER_GRACE_MS,
        &phones,
    )
    .unwrap_err();
    assert_eq!(
        (denied.status, &denied.body["error"]),
        (410, &json!("ring_expired"))
    );
}

#[test]
fn rings_are_read_back_as_they_were_kept() {
    let known = |agent_id: &str| (agent_id == "a-theo").then(theo);
    let people = People {
        roster: &[],
        known: &known,
    };
    let anyone = |_: &str| true;
    let mut rings = Rings::default();
    let mut out = Effects::default();
    let admitted = rings
        .admit(
            &asked(&Value::Null, None),
            people,
            &world(&anyone),
            1_000,
            &mut out,
        )
        .unwrap();
    let admitted = placed(admitted);
    rings.place(admitted, "/audio/1000__theo-97e5.mp3", "1", 1_000, &mut out);
    rings
        .change(
            &json!({ "enabled": false, "show_reason": true }),
            2_000,
            &mut out,
        )
        .unwrap();
    let kept = serde_json::to_vec(rings.rings()).unwrap();
    let again = Rings::kept(
        serde_json::from_slice(&kept).unwrap(),
        rings.audit().to_vec(),
        &rings.settings(),
        rings.voip().to_vec(),
    );
    assert_eq!(again, rings);
    assert!(again.shows_reason());
    // What was kept before a field was there is read with the field empty.
    let old = json!([{
        "ring_id": "rng_1", "session": "s", "persona": "P", "agent_id": "a", "reason": "r",
        "opening_line": "o", "state": "missed", "created_at": 1, "expires_at": 2,
    }]);
    let read: Vec<Ring> = serde_json::from_value(old).unwrap();
    assert_eq!((read[0].ended_at, read[0].call_id.as_str()), (None, ""));
}

/// A live ring kept by the build before this one (its snapshot naming the model, its digest
/// of that snapshot, no model kept beside its ids) is read as it was kept: its snapshot and
/// its digest are the stored ones, written out again unchanged, and nothing reckons a digest
/// again (the join is held to the stored one). It runs on the model every app takes.
#[test]
fn a_live_ring_kept_by_the_build_before_keeps_its_snapshot_and_its_digest() {
    let snapshot = json!({
        "schema": 1, "host_id": "host-1", "agent": { "agent_id": "a", "session": "s" },
        "provider": "openai", "model": "gpt-live-1", "voice": "marin", "language": "nb-NO",
    });
    let digest = crate::live_call::digest(&snapshot);
    let kept = json!([{
        "ring_id": "rng_1", "session": "s", "persona": "P", "agent_id": "a", "reason": "r",
        "opening_line": "o", "state": "answered", "created_at": 1, "expires_at": 2,
        "conversation_mode": "agent_live_v1",
        "_live": {
            "snapshot": snapshot, "context_digest": digest, "call_id": "alv_1",
            "call_epoch": 1, "attempt_id": "att_1", "phase": "answered_waiting_join",
            "join_expires_at": 9_000_000_000_000_i64,
        },
    }]);
    let read: Vec<Ring> = serde_json::from_value(kept.clone()).unwrap();
    let live = read[0].live.as_deref().unwrap();
    assert_eq!(
        (&live.snapshot, live.context_digest.as_str()),
        (&snapshot, digest.as_str())
    );
    assert_eq!(live.running(), "gpt-live-1");
    let again = serde_json::to_value(&read).unwrap();
    assert_eq!(again[0]["_live"]["snapshot"], snapshot);
    assert_eq!(again[0]["_live"]["context_digest"], json!(digest));
    assert!(
        again[0]["_live"].get("model").is_none(),
        "no model is added to what was kept"
    );
    // Kept again, and read again: the very same.
    let twice: Vec<Ring> = serde_json::from_value(again).unwrap();
    assert_eq!(twice, read);
}
