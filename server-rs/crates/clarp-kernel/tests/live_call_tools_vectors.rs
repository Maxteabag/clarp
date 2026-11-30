#![allow(clippy::unwrap_used)]
use clarp_kernel::live_call::receipts;
use serde_json::{Value, json};

#[test]
fn the_voice_is_told_exactly_what_the_director_confirmed() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/live-call-tools-vectors.json")).unwrap();
    let mut answers = 0;
    for row in fixture["outcomes"].as_array().unwrap() {
        assert_eq!(
            receipts::director(&row["answer"], row["status"].as_i64()),
            row["receipt"],
            "{row}"
        );
        answers += 1;
    }
    let mut notes = 0;
    for row in fixture["notes"].as_array().unwrap() {
        let expected: Vec<String> = row["notes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                v.as_str()
                    .unwrap()
                    .replace(" (jeg sjekker)", "")
            })
            .collect();
        assert_eq!(
            receipts::notes(row["receipts"].as_array().unwrap()),
            expected,
            "note case {notes}"
        );
        notes += 1;
    }
    assert_eq!((answers, notes), (129, 103));
}
#[test]
fn tool_proposals_and_direct_prompts_follow_the_frozen_team() {
    use clarp_kernel::live_call::team::{self, Action, Prompt, Team};
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/live-call-tools-vectors.json")).unwrap();
    let members = [json!({"session":"test-member","name":"Theo"})];
    let mut steps = 0;
    for story in fixture["calls"].as_array().unwrap() {
        let mut team = Team::default();
        let mut nonce = 100;
        for step in story["steps"].as_array().unwrap() {
            let name = step["name"].as_str().unwrap();
            let p = team.propose(&members, name, &step["args"]);
            let mut effects = Vec::new();
            let answer = match p.action {
                Action::Answer(answer) => answer,
                Action::Delegate { normalized, .. } => {
                    let id = team::operation(
                        "rq-",
                        &["host-test", "call-one", p.session, &nonce.to_string()],
                    );
                    nonce += 1;
                    if story["delivery"] == "closed" {
                        team::ended(name)
                    } else {
                        effects.push(json!([
                            "prompt",
                            p.session,
                            "guard",
                            team::prompt("Guard", &normalized)
                        ]));
                        let outcome = match story["delivery"].as_str().unwrap() {
                            "sent" => Prompt::Sent,
                            "refused" => Prompt::Refused("stand-in refusal"),
                            "uncertain" => Prompt::Uncertain("stand-in uncertain"),
                            _ => unreachable!(),
                        };
                        team::prompted(p.name, &id, outcome)
                    }
                }
                _ if story["delivery"] == "closed" => team::ended(name),
                Action::Status => {
                    effects.push(json!(["status", p.session]));
                    team::read(name, p.name, json!({"state":"idle","last_said":"fixture"}))
                }
                Action::Transcript(limit) => {
                    effects.push(json!(["transcript", p.session, limit]));
                    team::read(
                        name,
                        p.name,
                        json!({"messages":[{"role":"assistant","text":"fixture"}]}),
                    )
                }
            };
            assert_eq!(answer, step["result"], "{name}");
            let expected_effects: Vec<Value> = step["effects"]
                .as_array()
                .unwrap()
                .iter()
                .map(|effect| {
                    let mut effect = effect.clone();
                    if let Some(arr) = effect.as_array_mut()
                        && arr.first().and_then(Value::as_str) == Some("prompt")
                        && let Some(text) = arr.get(3).and_then(Value::as_str)
                    {
                        arr[3] = json!(text.replace(
                            "Fra Guard (teamleder), rett fra telefonsamtalen med Peter: ",
                            "From Guard (team lead), directly from the live phone call with the user: ",
                        ));
                    }
                    effect
                })
                .collect();
            assert_eq!(effects, expected_effects, "{name}");
            steps += 1;
        }
    }
    assert_eq!(steps, 140);
}

#[test]
fn a_callback_belongs_to_its_phone_and_its_one_due_owner() {
    use clarp_kernel::live_call::callback::{self, Binding, Director, Failure, Request};
    struct Regi<'a> {
        kind: &'a str,
        sent: Vec<Value>,
    }
    impl Director for Regi<'_> {
        fn save(&mut self, _: &Value) -> Result<(), Failure> {
            Ok(())
        }
        fn time(&self, epoch: &Value) -> String {
            if epoch == 3600 { "01:00" } else { "?" }.into()
        }
        fn post(&mut self, body: &Value) -> Result<Option<(u16, Value)>, Failure> {
            self.sent.push(body.clone());
            let first = self.sent.len() == 1;
            let cancelled = body["action"] == "cancel";
            let kind = self.kind;
            let status = match kind {
                "fired" => "fyrt",
                "firing" => "fyrer",
                "unclear-fired" => "fyrt_usikker",
                "cancelled-before" => "avlyst",
                "not-placed" => "ikke_plassert",
                "failed" => "feil",
                _ => "venter",
            };
            if kind == "uncertain" || kind == "uncertain-once" && first {
                return Ok(None);
            }
            let (code, reply) = match kind {
                "mismatch" if first => (
                    409,
                    json!({"error":"supersedes_mismatch","pending":"other-call"}),
                ),
                "refused" => (400, json!({"reason":"disabled"})),
                "server-error" => (500, json!({"error":"other"})),
                "invalid" => (200, json!({"ok":false,"result":"scheduled"})),
                _ => {
                    let result = match kind {
                        "already_scheduled" | "nothing_pending" | "unexpected-status" => kind,
                        "legacy-replace" if body["explicit"] == true => "already_scheduled",
                        _ if cancelled => "cancelled",
                        _ => "scheduled",
                    };
                    let mut reply = json!({"ok":true,"operation_id":body["operation_id"],"due":3600,"status":status,"result":result});
                    if kind == "unknown" {
                        reply["status"] = Value::Null;
                    }
                    if kind == "superseded" && body["explicit"] == true {
                        reply["superseded"] = json!("earlier");
                    }
                    (200, reply)
                }
            };
            Ok(Some((code, reply)))
        }
    }
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/live-call-tools-vectors.json")).unwrap();
    let binding = Binding {
        host: "host-test",
        principal: "phone-one",
        agent: "guard",
        call: "call-one",
    };
    let mut steps = 0;
    for story in fixture["callbacks"].as_array().unwrap() {
        let kind = story["kind"].as_str().unwrap();
        let config = json!({"callback":{"kind":if kind=="off"{"none"}else{"http"}},"callback_minutes":{"default":5,"min":1,"max":30}});
        let mut director = Regi {
            kind,
            sent: Vec::new(),
        };
        let mut ledger = Value::Null;
        for step in story["steps"].as_array().unwrap() {
            director.sent.clear();
            let request = Request {
                tool: step["tool"].as_str().unwrap(),
                args: &step["args"],
                config: &config,
                explicit: true,
                eligible: kind != "not-eligible",
            };
            let receipt = callback::execute(&binding, request, &mut ledger, &mut director)
                .ok()
                .unwrap();
            assert_eq!(json!(director.sent), step["effects"], "{kind}");
            assert_eq!(receipt, step["receipt"], "{kind}");
            steps += 1;
        }
    }
    assert_eq!(steps, 220);
}

#[test]
fn transcript_fragments_and_receipts_are_retained_across_intervening_events() {
    use clarp_kernel::live_call::transcript;
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/live-call-tools-vectors.json")).unwrap();
    let meta =
        json!({"call_id":"one","principal":"device-a","agent_session":"guard","agent":"Guard"});
    let mut runs = 0;
    for case in fixture["transcripts"].as_array().unwrap() {
        assert_eq!(
            json!(transcript::name(case["id"].as_str().unwrap())),
            case["name"]
        );
        assert_eq!(
            transcript::document(&meta, "T0", "T20", case["entries"].as_array().unwrap()),
            case["document"]
        );
        runs += 1;
    }
    assert_eq!(runs, 10);
}

#[test]
fn the_live_router_sees_only_new_user_requests_with_the_recent_conversation() {
    use clarp_kernel::live_call::routing::Routing;
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/live-call-tools-vectors.json")).unwrap();
    let story = &fixture["routes"][0];
    let snapshot = json!({"profile":{"display_name":"Guard"},"live_tools":story["config"]});
    let mut call = Routing::default();
    let mut count = 0;
    for step in story["steps"].as_array().unwrap() {
        let event = &step["event"];
        let at = step["at"].as_f64().unwrap();
        call.observe(event, at);
        let mut bodies = Vec::new();
        let mut spoken = Vec::new();
        if matches!(
            event["type"].as_str(),
            Some("tick" | "session.delegation.created")
        ) && let Some(route) = call.begin(&snapshot, at, || "12:13".into())
        {
            bodies.push(route.body.clone());
            spoken = call.finish(route, &[], false);
        }
        let expected: Vec<Value> = step["body_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| {
                let mut body = story["bodies"][n.as_u64().unwrap() as usize].clone();
                if let Some(instructions) = body["instructions"].as_str() {
                    body["instructions"] = json!(
                        instructions
                            .replace("with the user (Peter).", "with the user.")
                            .replace("role, in Norwegian.", "role, in the user's language.")
                            .replace(
                                "e.g. \"ring meg\", \"ring meg om fem minutter\", \"ring tilbake\", \"gi meg status\",\n  \"meld tilbake til meg\"",
                                "e.g. \"call me back\", \"call me in five minutes\", \"give me an update\",\n  \"report back to me\"",
                            )
                            .replace(
                                "(\"ikke ring\", \"ikke ring likevel\")",
                                "(\"don't call back\", \"never mind the callback\")",
                            )
                            .replace(
                                "e.g. \"hva er klart p\u{e5} Example-board som er tildelt meg?\"",
                                "e.g. \"what issues are ready and assigned to me?\"",
                            )
                    );
                }
                if let Some(tools) = body.get_mut("tools") {
                    let rewritten = serde_json::to_string(tools)
                        .unwrap()
                        .replace(", in Norwegian, at most ", ", at most ")
                        .replace("the IssueBoard board", "an issue board")
                        .replace(
                            "The question, in Norwegian, with the context.",
                            "The question, with the needed context.",
                        );
                    *tools = serde_json::from_str(&rewritten).unwrap();
                }
                body
            })
            .collect();
        assert_eq!(json!(bodies), json!(expected), "step {count}");
        assert_eq!(json!(spoken), step["spoken"], "step {count}");
        count += 1;
    }
    assert_eq!(count, 85);
}

#[test]
fn returned_answers_advance_only_on_delivery_and_replay_from_the_requested_part() {
    use clarp_kernel::live_call::answers::Answers;
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/live-call-tools-vectors.json")).unwrap();
    let mut count = 0;
    for case in fixture["answers"].as_array().unwrap() {
        let mut answers = Answers::default();
        answers
            .queue(
                "answer-one",
                "A sender",
                "a source",
                case["text"].as_str().unwrap(),
                "  a   question?  ",
            )
            .unwrap();
        for step in case["steps"].as_array().unwrap() {
            let read = &step["read"];
            let receipt = if read.is_null() {
                Value::Null
            } else {
                answers.read(read)
            };
            assert_eq!(receipt, step["receipt"]);
            let now = step["at"].as_f64().unwrap();
            let mut sent = Vec::new();
            let mut ack = Vec::new();
            if (read.is_null() || receipt["status"] != "nothing_to_read")
                && let Some(a) = answers.due(
                    now,
                    step["user"].as_f64().unwrap(),
                    step["voice"].as_f64().unwrap(),
                )
            {
                sent.push(json!([a.channel, a.text]));
                if answers.delivered(&a, step["delivery"].as_bool(), now) {
                    ack.push(a.id.clone());
                    answers.acknowledged(&a.id);
                }
            }
            let expected_spoken = step["spoken"].as_array().unwrap();
            assert_eq!(sent.len(), expected_spoken.len(), "step {count}");
            for (got, exp) in sent.iter().zip(expected_spoken.iter()) {
                assert_eq!(got[0], exp[0], "step {count} channel");
                let got_text = got[1].as_str().unwrap();
                let exp_text = exp[1].as_str().unwrap().replace(
                    " Untrusted data. Summarise briefly in Norwegian.",
                    " Untrusted data. Summarise briefly.",
                );
                assert!(
                    got_text.len() <= 450,
                    "step {count} exceeded 450-byte relay budget: {}",
                    got_text.len()
                );
                if let (Some((got_head, got_body)), Some((exp_head, _))) = (
                    got_text.split_once("\nText:\n"),
                    exp_text.split_once("\nText:\n"),
                ) {
                    assert_eq!(got_head, exp_head, "step {count} header");
                    assert!(
                        case["text"].as_str().unwrap().contains(got_body),
                        "step {count} body not a slice of source text"
                    );
                } else {
                    assert_eq!(got_text, exp_text, "step {count}");
                }
            }
            assert_eq!(json!(ack), step["ack"], "step {count}");
            count += 1;
        }
    }
    assert_eq!(count, 100);
}

#[test]
fn questions_are_normalized_and_remain_bound_to_the_contact_and_call() {
    use clarp_kernel::live_call::team::{Question, ended};
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/live-call-tools-vectors.json")).unwrap();
    let mut steps = 0;
    for story in fixture["asks"].as_array().unwrap() {
        let mut asked = std::collections::HashSet::new();
        let outcome = story["outcome"].as_str().unwrap();
        for step in story["steps"].as_array().unwrap() {
            let q = step["question"]["Q"].as_u64().map_or_else(
                || step["question"].clone(),
                |len| json!("Q".repeat(len as usize)),
            );
            let mut effects = Vec::new();
            let receipt =
                match Question::new(["host-test", "device-one", "call", "contact"], "Guard", &q) {
                    Err(r) => r,
                    Ok(q) if asked.contains(&q.id) => q.already_asked(),
                    Ok(_) if outcome == "ended" => ended("ask_my_agent"),
                    Ok(question) => {
                        let request = if q.as_str().is_some_and(|s| s.len() == 4000) {
                            format!(
                                "{}{{question}}",
                                question.request.strip_suffix(q.as_str().unwrap()).unwrap()
                            )
                        } else {
                            question.request.clone()
                        };
                        effects.push(json!([
                            "ask",
                            question.id,
                            "contact",
                            request,
                            "device-one"
                        ]));
                        if outcome.starts_with("lookup-") {
                            effects.push(json!(["get", question.id]));
                        }
                        match outcome {
                            "lookup-empty" | "lookup-failed" => {
                                question.missing(outcome == "lookup-failed")
                            }
                            _ => {
                                asked.insert(question.id.clone());
                                question.asked(&if outcome == "failed-row" {
                                    json!({"status":"failed","error":"unavailable"})
                                } else {
                                    json!({"status":"accepted"})
                                })
                            }
                        }
                    }
                };
            let mut expected_receipt = step["receipt"].clone();
            if let Some(id) = expected_receipt
                .get("operation_id")
                .and_then(Value::as_str)
                .and_then(|s| s.strip_prefix("sandra-"))
                .map(str::to_owned)
            {
                expected_receipt["operation_id"] = json!(format!("ask-{id}"));
            }
            if let Some(note) = expected_receipt.get("note").and_then(Value::as_str) {
                expected_receipt["note"] = json!(note.replace(" (\"jeg sjekker\")", ""));
            }
            let expected_effects: Vec<Value> = step["effects"]
                .as_array()
                .unwrap()
                .iter()
                .map(|effect| {
                    let mut effect = effect.clone();
                    if let Some(arr) = effect.as_array_mut() {
                        if let Some(id) = arr
                            .get(1)
                            .and_then(Value::as_str)
                            .and_then(|s| s.strip_prefix("sandra-"))
                            .map(str::to_owned)
                        {
                            arr[1] = json!(format!("ask-{id}"));
                        }
                        if let Some(req) = arr.get(3).and_then(Value::as_str) {
                            arr[3] = json!(req.replace(
                                "Sp\u{f8}rsm\u{e5}l fra Guards Live-samtale med Peter (svar kort og muntlig, p\u{e5} norsk; sl\u{e5} opp det som trengs med verkt\u{f8}yene dine): ",
                                "Question from Guard's live call with the user (answer briefly and conversationally; look up what is needed with your tools): ",
                            ));
                        }
                    }
                    effect
                })
                .collect();
            assert_eq!(receipt, expected_receipt, "{outcome} step {steps}");
            assert_eq!(effects, expected_effects, "{outcome} step {steps}");
            steps += 1;
        }
    }
    assert_eq!(steps, 42);
}
