#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashSet;

use clarp_kernel::conversation::{Reply, ToolCall, ToolStatus};
use clarp_kernel::failures;
use clarp_kernel::live::Glimpse;
use clarp_kernel::takeover::{self, Input};
use clarp_kernel::told;
use clarp_kernel::turn::{Activity, ProviderRetry, RunOutcome};
use clarp_spool::{Entry, Record, ShimEvent};
use serde_json::{Value, json};

use crate::{Backend, Interpreter, Signal, TurnSpec};
use std::path::PathBuf;

use super::shown::Shown;
use super::*;

fn read(lines: &[&str], exit: (Option<i32>, Option<i32>)) -> Vec<Signal> {
    let mut interpreter = ClaudeInterpreter::new(7, "m7");
    let mut out = Vec::new();
    let mut t = 1_000;
    for line in lines {
        t += 10;
        let entry = match line.strip_prefix("ERR ") {
            Some(error) => Entry::Err(error.to_string()),
            None => Entry::Out((*line).to_string()),
        };
        interpreter.on_record(&Record { t, entry }, &mut out);
    }
    let gone = Entry::Shim(ShimEvent::Exited {
        code: exit.0,
        signal: exit.1,
    });
    interpreter.on_record(
        &Record {
            t: t + 10,
            entry: gone.clone(),
        },
        &mut out,
    );
    let settled = out.len();
    interpreter.on_record(
        &Record {
            t: t + 20,
            entry: gone,
        },
        &mut out,
    );
    assert_eq!(out.len(), settled, "a turn ends once");
    out
}

/// What a turn did: the signals without the reply as it grows, and without what the tool
/// says of itself.
fn durable(signals: &[Signal]) -> Vec<Signal> {
    signals
        .iter()
        .filter(|signal| {
            !matches!(
                signal,
                Signal::Live(_)
                    | Signal::Glimpse(_)
                    | Signal::Model(_)
                    | Signal::Usage { .. }
                    | Signal::Context { .. }
                    | Signal::Compacted(_)
                    | Signal::Concluded
                    | Signal::Answered
                    | Signal::Cost { .. }
            )
        })
        .cloned()
        .collect()
}

#[test]
fn what_is_shown_of_a_stream_is_what_the_python_host_shows() {
    use clarp_kernel::live::Hub;

    let vectors: Value = serde_json::from_str(include_str!(
        "../../../clarp-kernel/tests/fixtures/live-vectors.json"
    ))
    .unwrap();
    let cases = vectors["claude"].as_array().unwrap();
    assert!(cases.len() >= 4);
    let row = |message: &str| {
        Some(format!(
            "r-{}",
            message.strip_prefix("msg_").unwrap_or(message)
        ))
    };
    let mut held = 0;
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let mut hub = Hub::new("epoch-1", "agent-1", "");
        let mut shown = Shown::default();
        for (place, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            let now = step["at"].as_i64().unwrap();
            let events = if let Some(turn) = step["begin"].as_str() {
                hub.begin_turn("claire", "conv-1", turn, None, "user", now)
            } else if let Some(status) = step["end"].as_str() {
                hub.end_turn(status, None, now)
            } else if step.get("fire").is_some() {
                hub.fire(now)
            } else {
                let mut signals = Vec::new();
                shown.see(&step["event"], Some(&row), &mut signals);
                let mut events = Vec::new();
                for signal in &signals {
                    if let Signal::Glimpse(glimpse) = signal {
                        events.extend(hub.show(glimpse, Some("tr-1"), now));
                    }
                }
                events
            };
            let said = format!("{name}, step {place}: {step}");
            assert_eq!(json!(events), step["events"], "{said}");
            assert_eq!(json!(hub.due_ms()), step["due"], "{said}: held back until");
            held += events.len();
        }
        let after = &case["after"];
        let (snapshot, events) = hub
            .snapshot(after["at"].as_i64().unwrap())
            .unwrap_or((Value::Null, Vec::new()));
        assert_eq!(json!(events), after["events"], "{name}: at the end");
        assert_eq!(snapshot, after["snapshot"], "{name}: the snapshot");
    }
    assert!(held > 50, "{held} events were compared");
}

#[test]
fn what_the_tool_says_of_itself_is_passed_on() {
    let signals = read(
        &[
            INIT,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"done","usage":{"input_tokens":5,"output_tokens":7}}"#,
        ],
        (Some(0), None),
    );
    assert_eq!(signals[0], Signal::Model("m".to_string()));
    assert!(signals.contains(&Signal::Usage {
        tokens_in: 5,
        tokens_out: 7
    }));
}

#[test]
fn what_a_turn_took_in_counts_what_it_read_from_the_cache_and_wrote_to_it() {
    let used = |usage: &str| {
        let result = format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"done","usage":{usage}}}"#
        );
        let signals = read(&[INIT, &result], (Some(0), None));
        let mut said = signals.into_iter().filter_map(|signal| match signal {
            Signal::Usage {
                tokens_in,
                tokens_out,
            } => Some((tokens_in, tokens_out)),
            _ => None,
        });
        said.next()
    };
    assert_eq!(
        used(
            r#"{"input_tokens":5,"cache_creation_input_tokens":100,"cache_read_input_tokens":1000,"output_tokens":7}"#
        ),
        Some((1105, 7))
    );
    // How full the conversation is, is what the last answer was made from: not that sum.
    let answer = |usage: &str| {
        format!(
            r#"{{"type":"assistant","message":{{"id":"msg_1","role":"assistant","content":[{{"type":"text","text":"x"}}],"usage":{usage}}}}}"#
        )
    };
    let (first, last) = (
        answer(r#"{"input_tokens":3,"cache_read_input_tokens":900,"output_tokens":9}"#),
        answer(
            r#"{"input_tokens":4,"cache_creation_input_tokens":50,"cache_read_input_tokens":1000}"#,
        ),
    );
    let result = r#"{"type":"result","subtype":"success","is_error":false,"result":"x","usage":{"input_tokens":7,"cache_creation_input_tokens":50,"cache_read_input_tokens":1900,"output_tokens":20}}"#;
    let signals = read(&[INIT, &first, &last, result], (Some(0), None));
    let held: Vec<u64> = signals
        .iter()
        .filter_map(|signal| match signal {
            Signal::Context { tokens } => Some(*tokens),
            _ => None,
        })
        .collect();
    assert_eq!(
        held,
        [903, 1054],
        "each answer says how full it found the conversation"
    );
    assert!(signals.contains(&Signal::Usage {
        tokens_in: 1957,
        tokens_out: 20
    }));
    // What a turn cost is told where the tool says it, to the millionth of a dollar.
    let costing = |said: &str| {
        let result = format!(
            r#"{{"type":"result","subtype":"success","is_error":false,"result":"x","total_cost_usd":{said}}}"#
        );
        let signals = read(&[INIT, &result], (Some(0), None));
        let mut costs = signals.into_iter().filter_map(|signal| match signal {
            Signal::Cost { micros } => Some(micros),
            _ => None,
        });
        costs.next()
    };
    assert_eq!(costing("0.0125"), Some(12_500));
    assert_eq!(costing("0.01234567"), Some(12_346));
    assert_eq!(costing("0"), Some(0));
    assert_eq!(costing("null"), None);
    assert_eq!(costing("-1"), None);
    assert_eq!(costing("\"0.5\""), None);
    // What it does not say counts as none; a turn that says nothing of its use says none.
    assert_eq!(used(r#"{"output_tokens":3}"#), Some((0, 3)));
    assert_eq!(used(r#"{"cache_read_input_tokens":40}"#), Some((40, 0)));
    assert_eq!(used("{}"), None);
    assert_eq!(used("null"), None);
}

const INIT: &str = r#"{"type":"system","subtype":"init","session_id":"sess-1","model":"m"}"#;
const RESULT: &str =
    r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;

fn stream(piece: &str) -> String {
    format!(r#"{{"type":"stream_event","event":{piece},"parent_tool_use_id":null}}"#)
}

#[test]
fn a_streamed_turn_with_a_tool_call_becomes_replies_a_tool_and_an_end() {
    let lines = [
        INIT.to_string(),
        stream(r#"{"type":"message_start","message":{"id":"msg_1","role":"assistant"}}"#),
        stream(r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#),
        stream(r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hm"}}"#),
        stream(r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#),
        stream(r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"I will "}}"#),
        stream(r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"look."}}"#),
        r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"text","text":"I will look."}]}}"#.to_string(),
        stream(r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"Bash","input":{}}}"#),
        stream(r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"command\""}}"#),
        r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}]}}"#.to_string(),
        stream(r#"{"type":"message_stop"}"#),
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"text","text":"a.txt"}]}]}}"#.to_string(),
        stream(r#"{"type":"message_start","message":{"id":"msg_2","role":"assistant"}}"#),
        stream(r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#),
        stream(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"One file."}}"#),
        r#"{"type":"assistant","message":{"id":"msg_2","content":[{"type":"text","text":"One file."}]}}"#.to_string(),
        stream(r#"{"type":"message_stop"}"#),
        RESULT.to_string(),
    ];
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let signals = read(&lines, (Some(0), None));

    let live: Vec<&str> = signals
        .iter()
        .filter_map(|signal| match signal {
            Signal::Live(live) => Some(live.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        live,
        vec!["I will ", "I will look.", "One file."],
        "the reply is shown as it grows, and the whole message is not taken twice"
    );
    assert!(
        signals
            .iter()
            .any(|signal| matches!(signal, Signal::Live(live) if live.id == "r-1")),
        "the growing reply has the id the finished one will have"
    );

    let tool = |status, output: Option<&str>, ended_at_ms| ToolCall {
        origin: clarp_kernel::turn::Origin::User,
        id: "toolu_1".to_string(),
        turn: 7,
        name: "Bash".to_string(),
        input: json!({"command": "ls"}),
        status,
        output: output.map(str::to_string),
        started_at_ms: 1_110,
        ended_at_ms,
        reply: Some("r-1".to_string()),
        ..ToolCall::default()
    };
    // The message is one reply: what it said and the tool it calls. It is told when it
    // is whole, and the tool's use after it.
    assert_eq!(
        durable(&signals),
        vec![
            Signal::Bound {
                backend_session: "sess-1".to_string()
            },
            Signal::Moved(Activity::Thinking),
            Signal::Moved(Activity::Responding),
            Signal::Moved(Activity::Tool {
                name: "Bash".to_string()
            }),
            Signal::Reply(Reply {
                origin: clarp_kernel::turn::Origin::User,
                id: "r-1".to_string(),
                turn: 7,
                text: "I will look.".to_string(),
                trace_id: None,
                tools: vec!["toolu_1".to_string()],
                backend_session: None,
            }),
            Signal::Tool(tool(ToolStatus::Running, None, None)),
            Signal::Tool(tool(ToolStatus::Ok, Some("a.txt"), Some(1_130))),
            Signal::Moved(Activity::Thinking),
            Signal::Moved(Activity::Responding),
            Signal::Reply(Reply {
                origin: clarp_kernel::turn::Origin::User,
                id: "r-2".to_string(),
                turn: 7,
                text: "One file.".to_string(),
                trace_id: None,
                ..Reply::default()
            }),
            Signal::Ended(RunOutcome::Completed),
        ]
    );
}

/// What a turn put into the conversation, in a line each: a reply with the tools it
/// calls, a tool's use with the reply it is shown on and how it stands.
fn pieces(signals: &[Signal]) -> Vec<String> {
    signals
        .iter()
        .filter_map(|signal| match signal {
            Signal::Reply(reply) => {
                Some(format!("{} {:?} {:?}", reply.id, reply.text, reply.tools))
            }
            Signal::Tool(call) => Some(format!(
                "{} on {} {:?} {:?}",
                call.id,
                call.reply.as_deref().unwrap_or("nothing"),
                call.status,
                call.output.as_deref().unwrap_or("")
            )),
            _ => None,
        })
        .collect()
}

#[test]
fn a_message_that_only_calls_tools_is_a_reply_that_says_nothing() {
    // Whole messages, as a tool that does not stream says them: the message is whole
    // when what its calls gave back arrives.
    let signals = read(
        &[
            INIT,
            r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"/a"}},{"type":"tool_use","id":"toolu_2","name":"Grep","input":{"pattern":"x"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"one"},{"type":"tool_result","tool_use_id":"toolu_2","content":[{"type":"text","text":"two"},{"type":"image"},{"type":"text","text":""},{"content":"three"}],"is_error":true}]}}"#,
            r#"{"type":"assistant","message":{"id":"msg_2","content":[{"type":"text","text":"Done."}]}}"#,
            RESULT,
        ],
        (Some(0), None),
    );
    assert_eq!(
        pieces(&signals),
        [
            r#"r-1 "" ["toolu_1", "toolu_2"]"#,
            r#"toolu_1 on r-1 Running """#,
            r#"toolu_2 on r-1 Running """#,
            r#"toolu_1 on r-1 Ok "one""#,
            // What came back in parts is what the parts say, one under the other.
            "toolu_2 on r-1 Error \"two\\nthree\"",
            r#"r-2 "Done." []"#,
        ]
    );
}

#[test]
fn a_reply_is_told_once_and_more_of_its_message_is_another() {
    // What a call gave back arrives before the message that made it has stopped: the
    // message is whole enough to be told. What it goes on with is a reply of its own.
    let lines = [
        INIT.to_string(),
        stream(r#"{"type":"message_start","message":{"id":"msg_1","role":"assistant"}}"#),
        r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}]}}"#.to_string(),
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"a.txt"}]}}"#.to_string(),
        r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"tool_use","id":"toolu_2","name":"Bash","input":{"command":"pwd"}}]}}"#.to_string(),
        stream(r#"{"type":"message_stop"}"#),
    ];
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    // The process goes before the second call returns.
    let signals = read(&lines, (None, Some(9)));
    assert_eq!(
        pieces(&signals),
        [
            r#"r-1 "" ["toolu_1"]"#,
            r#"toolu_1 on r-1 Running """#,
            r#"toolu_1 on r-1 Ok "a.txt""#,
            r#"r-1-2 "" ["toolu_2"]"#,
            r#"toolu_2 on r-1-2 Running """#,
        ]
    );
}

#[test]
fn whole_messages_alone_are_enough() {
    // A tool that does not stream piece by piece still says everything in whole messages.
    let signals = read(
        &[
            INIT,
            r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"text","text":"First."}]}}"#,
            r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"text","text":"Second."}]}}"#,
            r#"{"type":"assistant","message":{"id":"msg_2","content":[{"type":"text","text":"Third."}]}}"#,
            RESULT,
        ],
        (Some(0), None),
    );
    let replies: Vec<(&str, &str)> = signals
        .iter()
        .filter_map(|signal| match signal {
            Signal::Reply(reply) => Some((reply.id.as_str(), reply.text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        replies,
        vec![("r-1", "First.\n\nSecond."), ("r-2", "Third.")]
    );
    assert_eq!(signals.last(), Some(&Signal::Ended(RunOutcome::Completed)));
}

#[test]
fn a_keyless_snapshot_does_not_rewrite_streamed_paragraphs_or_hide_the_next_reply() {
    for started in [false, true] {
        let mut lines = vec![INIT.to_string()];
        if started {
            lines.push(stream(
                r#"{"type":"message_start","message":{"role":"assistant"}}"#,
            ));
        }
        lines.extend([
            stream(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"First."}}"#),
            stream(r#"{"type":"content_block_stop","index":0}"#),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"A stale snapshot."}]}}"#.to_string(),
            r#"{"type":"assistant","message":{"content":[{"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{}},{"type":"web_search_tool_result","text":"Not chat words","content":[{"type":"web_search_result","title":"A fixture"}]}]}}"#.to_string(),
            stream(r#"{"type":"content_block_start","index":3,"content_block":{"type":"text","text":"Second."}}"#),
            stream(r#"{"type":"content_block_stop","index":3}"#),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Second."}]}}"#.to_string(),
            stream(r#"{"type":"message_stop"}"#),
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Whole-only first."},{"type":"thinking","thinking":"Not for chat"},{"type":"text","text":"Whole-only second."}]}}"#.to_string(),
            RESULT.to_string(),
        ]);
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let signals = read(&lines, (Some(0), None));
        let growing: Vec<_> = signals
            .iter()
            .filter_map(|signal| match signal {
                Signal::Live(reply) => Some(reply.text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            growing,
            [
                "First.",
                "First.\n\nSecond.",
                "Whole-only first.",
                "Whole-only first.\n\nWhole-only second.",
            ]
        );
        let replies: Vec<_> = signals
            .iter()
            .filter_map(|signal| match signal {
                Signal::Reply(reply) => Some(reply),
                _ => None,
            })
            .collect();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0].text, growing[1]);
        assert_eq!(replies[0].tools, ["srvtoolu_1"]);
        assert_eq!(replies[1].text, growing[3]);
        let items: HashSet<_> = signals
            .iter()
            .filter_map(|signal| match signal {
                Signal::Glimpse(Glimpse::Message {
                    id, row: Some(row), ..
                }) if row == &replies[0].id => Some(id),
                _ => None,
            })
            .collect();
        assert_eq!(items.len(), 1);
    }
}

#[test]
fn what_is_not_this_agents_reply_is_left_alone() {
    let signals = read(
        &[
            "Warning: something the tool printed that is not an event",
            INIT,
            r#"{"type":"assistant","parent_tool_use_id":"toolu_9","message":{"id":"msg_sub","content":[{"type":"text","text":"a sub-agent speaking"}]}}"#,
            r#"{"type":"stream_event","parent_tool_use_id":"toolu_9","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"more of it"}}}"#,
            r#"{"type":"something_new","value":1}"#,
            RESULT,
        ],
        (Some(0), None),
    );
    assert_eq!(
        durable(&signals),
        vec![
            Signal::Bound {
                backend_session: "sess-1".to_string()
            },
            Signal::Ended(RunOutcome::Completed)
        ]
    );
}

#[test]
fn a_provider_asked_again_is_the_turns_activity_until_it_answers() {
    let retry = |attempt: u32, error: &str, status: u16| {
        format!(
            r#"{{"type":"system","subtype":"api_retry","attempt":{attempt},"max_retries":10,"retry_delay_ms":1191,"error_status":{status},"error":"{error}"}}"#
        )
    };
    let lines = [
        INIT.to_string(),
        retry(1, "overloaded", 529),
        retry(2, "overloaded", 529),
        stream(r#"{"type":"message_start","message":{"id":"msg_1","role":"assistant"}}"#),
        stream(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        stream(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#,
        ),
        stream(r#"{"type":"message_stop"}"#),
        RESULT.to_string(),
    ];
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let moves: Vec<Activity> = read(&lines, (Some(0), None))
        .into_iter()
        .filter_map(|signal| match signal {
            Signal::Moved(activity) => Some(activity),
            _ => None,
        })
        .collect();
    let tried = |attempt: u32| {
        Activity::Retrying(ProviderRetry {
            attempt,
            of: 10,
            error: "overloaded".to_string(),
            status: Some(529),
        })
    };
    assert_eq!(
        moves,
        vec![tried(1), tried(2), Activity::Thinking, Activity::Responding],
        "each try is told, and the provider's answer ends them"
    );
    // A try of which the tool says little is told all the same.
    let bare = read(
        &[INIT, r#"{"type":"system","subtype":"api_retry"}"#, RESULT],
        (Some(0), None),
    );
    assert!(
        bare.contains(&Signal::Moved(Activity::Retrying(ProviderRetry {
            attempt: 1,
            of: 0,
            error: String::new(),
            status: None,
        })))
    );
}

#[test]
fn a_retry_never_takes_the_place_of_a_compaction_or_a_tool() {
    let retry = r#"{"type":"system","subtype":"api_retry","attempt":1,"max_retries":10,"retry_delay_ms":600,"error_status":529,"error":"overloaded"}"#;
    let moves = |lines: &[&str]| -> Vec<Activity> {
        read(lines, (Some(0), None))
            .into_iter()
            .filter_map(|signal| match signal {
                Signal::Moved(activity) => Some(activity),
                _ => None,
            })
            .collect()
    };
    let compacted = moves(&[
        INIT,
        r#"{"type":"system","subtype":"status","status":"compacting"}"#,
        retry,
        r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual","pre_tokens":30000,"post_tokens":9000}}"#,
        RESULT,
    ]);
    assert_eq!(compacted, [Activity::Compacting, Activity::Thinking]);
    let tool = r#"{"type":"assistant","message":{"id":"msg_t","role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"ls"}}]}}"#;
    let working = moves(&[INIT, tool, retry, RESULT]);
    assert_eq!(
        working,
        [Activity::Tool {
            name: "Bash".to_string()
        }]
    );
}

#[test]
fn a_prompt_too_long_said_without_its_reason_is_read_from_the_words() {
    // How a tool that names no reason on its result, or writes no result, ends such a turn:
    // its error in the place of a message, and a bad exit.
    let said = "Prompt is too long · the request is ~1,529,000 tokens (limit 1,000,000)";
    let refused = format!(
        r#"{{"type":"assistant","error":"invalid_request","message":{{"id":"x","model":"<synthetic>","role":"assistant","content":[{{"type":"text","text":"{said}"}}]}}}}"#
    );
    let ended = read(&[INIT, refused.as_str()], (Some(1), None));
    let Some(Signal::Ended(RunOutcome::Failed { reason })) = ended.last() else {
        panic!("the turn fails: {ended:?}");
    };
    assert!(reason.starts_with(said), "{reason}");
    assert_eq!(failures::classify_error(reason), failures::PROMPT_TOO_LONG);
}

#[test]
fn a_prompt_too_long_for_the_model_is_a_failure_of_its_own() {
    let said = "Prompt is too long · the request is ~1050000 tokens (limit 1000000) but this conversation is only ~2648 tokens";
    let result = |said: &str| {
        format!(
            r#"{{"type":"result","subtype":"success","is_error":true,"result":"{said}","api_error_status":400,"terminal_reason":"prompt_too_long"}}"#
        )
    };
    let refused = format!(
        r#"{{"type":"assistant","error":"invalid_request","message":{{"id":"x","model":"<synthetic>","role":"assistant","content":[{{"type":"text","text":"{said}"}}]}}}}"#
    );
    for exit in [Some(0), Some(1)] {
        let ended = read(
            &[INIT, refused.as_str(), result(said).as_str()],
            (exit, None),
        );
        let Some(Signal::Ended(RunOutcome::Failed { reason })) = ended.last() else {
            panic!("the turn fails: {ended:?}");
        };
        assert_eq!(
            reason, said,
            "the tool's own words, and nothing of its exit"
        );
        assert_eq!(failures::classify_error(reason), failures::PROMPT_TOO_LONG);
    }
    // Words that do not say it themselves are read as the kind the tool named.
    let ended = read(
        &[INIT, result("Request too large").as_str()],
        (Some(1), None),
    );
    let Some(Signal::Ended(RunOutcome::Failed { reason })) = ended.last() else {
        panic!("the turn fails: {ended:?}");
    };
    assert_eq!(reason, "Prompt is too long: Request too large");
    assert_eq!(failures::classify_error(reason), failures::PROMPT_TOO_LONG);
}

#[test]
fn a_refusal_that_names_no_window_is_no_usage_limit() {
    // What Claude Code 2.1.321 says when the provider's servers hold requests back for a
    // moment: it tries again, is refused with no window named, and gives up in words of
    // its own that say it is not the account's limit.
    let said = "API Error: Server is temporarily limiting requests (not your usage limit) · Number of request tokens has exceeded your per-minute rate limit";
    let gave_up = format!(
        r#"{{"type":"assistant","error":"rate_limit","message":{{"id":"msg_held","model":"<synthetic>","role":"assistant","content":[{{"type":"text","text":"{said}"}}]}}}}"#
    );
    let result = format!(
        r#"{{"type":"result","subtype":"success","is_error":true,"result":"{said}","api_error_status":429,"terminal_reason":"api_error"}}"#
    );
    for exit in [Some(0), Some(1)] {
        let held = read(
            &[
                INIT,
                r#"{"type":"system","subtype":"api_retry","attempt":1,"max_retries":2,"retry_delay_ms":2000,"error_status":429,"error":"rate_limit"}"#,
                r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","isUsingOverage":false}}"#,
                gave_up.as_str(),
                result.as_str(),
            ],
            (exit, None),
        );
        match held.last() {
            Some(Signal::Ended(RunOutcome::Failed { reason })) => assert!(
                reason.starts_with(said),
                "the turn ends on the tool's own words, not on a usage limit: {reason}"
            ),
            other => panic!("the turn fails: {other:?}"),
        }
    }
}

/// What Claude Code 2.1.321 streams when the account's five-hour window is spent: the
/// refusal with the window and when it begins anew, the tool's own words where a message
/// would be, and a result that says it failed.
fn out_of_usage(info: &str) -> Vec<String> {
    let said = "You've hit your 5-hour limit · resets 6:27pm (Europe/Oslo)";
    vec![
        INIT.to_string(),
        format!(r#"{{"type":"rate_limit_event","rate_limit_info":{info}}}"#),
        format!(
            r#"{{"type":"assistant","error":"rate_limit","is_api_error_message":true,"api_error_status":429,"message":{{"id":"msg_out","model":"<synthetic>","role":"assistant","content":[{{"type":"text","text":"{said}"}}]}}}}"#
        ),
        format!(
            r#"{{"type":"result","subtype":"success","is_error":true,"api_error_status":429,"api_error":"usage_limit_reached","result":"{said}","terminal_reason":"api_error"}}"#
        ),
    ]
}

const SPENT: &str = r#"{"status":"rejected","resetsAt":1795454832,"rateLimitType":"five_hour","overageStatus":"rejected","overageDisabledReason":"out_of_credits","isUsingOverage":false,"unifiedWindows":{"five_hour":{"utilization":1,"resetsAt":1795454832,"status":"rejected"}}}"#;

#[test]
fn a_usage_limit_keeps_when_the_account_resets_and_the_tools_own_words() {
    let said = "You've hit your 5-hour limit · resets 6:27pm (Europe/Oslo)";
    for exit in [Some(0), Some(1)] {
        let lines = out_of_usage(SPENT);
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let signals = read(&lines, (exit, None));
        let ended = &signals[signals.len() - 2..];
        assert_eq!(
            ended,
            [
                Signal::OutUntil {
                    at_ms: 1_795_454_832_000
                },
                Signal::Ended(RunOutcome::Failed {
                    reason: said.to_string()
                })
            ],
            "exit {exit:?}"
        );
        assert_eq!(failures::classify_error(said), failures::USAGE_LIMIT);
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, Signal::Reply(_) | Signal::Notice(_))),
            "the tool's words are the turn's end, not a reply"
        );
    }
    // Where the refusal gives its time only with the window, that is the time. Words
    // that are not read as a usage limit say so before them.
    let lines = [
        INIT,
        r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"seven_day","unifiedWindows":{"seven_day":{"resetsAt":1795800000.4}}}}"#,
        r#"{"type":"result","subtype":"success","is_error":true,"result":"out for now"}"#,
    ];
    let signals = read(&lines, (Some(1), None));
    assert_eq!(
        signals[signals.len() - 2..],
        [
            Signal::OutUntil {
                at_ms: 1_795_800_000_400
            },
            Signal::Ended(RunOutcome::Failed {
                reason: format!("{USAGE_LIMIT}: out for now")
            })
        ]
    );
}

#[test]
fn an_account_that_goes_on_with_overage_is_not_out() {
    for overage in [
        r#""isUsingOverage":true"#,
        r#""overageStatus":"allowed""#,
        r#""overageStatus":"allowed_warning","isUsingOverage":false"#,
    ] {
        let info = format!(
            r#"{{"status":"rejected","resetsAt":1795454832,"rateLimitType":"five_hour",{overage}}}"#
        );
        // The tool goes on, and the turn completes.
        let refused = format!(r#"{{"type":"rate_limit_event","rate_limit_info":{info}}}"#);
        let done = [
            INIT,
            refused.as_str(),
            r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#,
        ];
        let signals = read(&done, (Some(0), None));
        assert_eq!(
            signals.last(),
            Some(&Signal::Ended(RunOutcome::Completed)),
            "{overage}"
        );
        // Where it fails all the same, it fails on its own words, not on the account.
        let lines = out_of_usage(&info);
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let signals = read(&lines, (Some(1), None));
        assert!(
            !signals
                .iter()
                .any(|signal| matches!(signal, Signal::OutUntil { .. })),
            "{overage}"
        );
        assert!(
            matches!(signals.last(), Some(Signal::Ended(RunOutcome::Failed { reason })) if !reason.starts_with(USAGE_LIMIT)),
            "{overage}: {:?}",
            signals.last()
        );
    }
}

#[test]
fn a_turn_that_completed_is_not_failed_by_a_refusal_on_the_way() {
    let refused = format!(r#"{{"type":"rate_limit_event","rate_limit_info":{SPENT}}}"#);
    let done = [
        INIT,
        refused.as_str(),
        r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#,
    ];
    let signals = read(&done, (Some(0), None));
    assert_eq!(signals.last(), Some(&Signal::Ended(RunOutcome::Completed)));
    assert!(
        !signals
            .iter()
            .any(|signal| matches!(signal, Signal::OutUntil { .. }))
    );
    // Without a result, or with a code that says it failed, it did not complete. The
    // answer of a result that is no error is not given as the tool's words on the limit.
    for (lines, exit) in [(&done[..2], Some(0)), (&done[..], Some(1))] {
        let signals = read(lines, (exit, None));
        assert_eq!(
            signals[signals.len() - 2..],
            [
                Signal::OutUntil {
                    at_ms: 1_795_454_832_000
                },
                Signal::Ended(RunOutcome::Failed {
                    reason: USAGE_LIMIT.to_string()
                })
            ],
            "{exit:?}"
        );
    }
    // Words that read as another failure first are not the turn's reason: the limit is.
    let timed_out = [
        INIT,
        refused.as_str(),
        r#"{"type":"result","subtype":"success","is_error":true,"result":"turn timed out"}"#,
    ];
    let signals = read(&timed_out, (Some(1), None));
    assert_eq!(
        signals.last(),
        Some(&Signal::Ended(RunOutcome::Failed {
            reason: USAGE_LIMIT.to_string()
        }))
    );
}

#[test]
fn the_ways_a_turn_fails_are_told_apart() {
    let limit = read(
        &[
            INIT,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","rateLimitType":"five_hour"}}"#,
        ],
        (Some(1), None),
    );
    assert!(
        !limit
            .iter()
            .any(|signal| matches!(signal, Signal::Notice(_) | Signal::Reply(_))),
        "the limit is told by the turn's end, not by a row of its own"
    );
    assert_eq!(
        limit.last(),
        Some(&Signal::Ended(RunOutcome::Failed {
            reason: USAGE_LIMIT.to_string()
        }))
    );

    let crashed = read(&[INIT, "ERR ", "ERR Error: no such model"], (Some(1), None));
    assert_eq!(
        crashed.last(),
        Some(&Signal::Ended(RunOutcome::Failed {
            reason: "Error: no such model".to_string()
        })),
        "a tool that fails says why on its standard error"
    );

    let silent = read(&[], (Some(3), None));
    assert_eq!(
        silent,
        vec![Signal::Ended(RunOutcome::Failed {
            reason: "claude exited with code 3".to_string()
        })]
    );

    let no_result = read(&[INIT], (Some(0), None));
    assert_eq!(
        no_result.last(),
        Some(&Signal::Ended(RunOutcome::Failed {
            reason: "claude ended without a result".to_string()
        }))
    );

    let refused = read(
        &[
            INIT,
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"result":"API Error: overloaded"}"#,
        ],
        (Some(0), None),
    );
    assert_eq!(
        refused.last(),
        Some(&Signal::Ended(RunOutcome::Failed {
            reason: "API Error: overloaded".to_string()
        }))
    );
}

#[test]
fn what_claude_code_says_went_wrong_is_the_reason_and_not_a_reply() {
    // As recorded on 15 Nov 2026 from a Claude Code whose login had expired.
    let signals = read(
        &[
            INIT,
            r#"{"type":"assistant","isApiErrorMessage":true,"error":"authentication_failed","message":{"id":"e1","model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"Failed to authenticate: OAuth session expired"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":true,"result":"Failed to authenticate: OAuth session expired"}"#,
            "ERR [claude-code:unrecognized_model]",
        ],
        (Some(1), None),
    );
    assert!(
        !signals
            .iter()
            .any(|signal| matches!(signal, Signal::Reply(_) | Signal::Live(_))),
        "the agent said nothing"
    );
    assert_eq!(
        signals.last(),
        Some(&Signal::Ended(RunOutcome::Failed {
            reason: "Failed to authenticate: OAuth session expired\n[claude-code:unrecognized_model]"
                .to_string()
        }))
    );
    // When the result says the same as the error, it is said once.
    let once = read(
        &[
            INIT,
            r#"{"type":"assistant","message":{"id":"e1","isApiErrorMessage":true,"content":[{"type":"text","text":"Credit balance is too low"}]}}"#,
            r#"{"type":"result","subtype":"success","is_error":true,"result":"Credit balance is too low"}"#,
        ],
        (Some(0), None),
    );
    assert_eq!(
        once.last(),
        Some(&Signal::Ended(RunOutcome::Failed {
            reason: "Credit balance is too low".to_string()
        }))
    );
}

#[test]
fn a_killed_turn_keeps_what_was_said_and_the_tool_it_had_called() {
    let lines = [
        INIT.to_string(),
        stream(r#"{"type":"message_start","message":{"id":"msg_1"}}"#),
        stream(r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Half a sen"}}"#),
        r#"{"type":"assistant","message":{"id":"msg_1","content":[{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"sleep 99"}}]}}"#.to_string(),
    ];
    let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
    let signals = durable(&read(&lines, (None, Some(15))));
    let tail = &signals[signals.len() - 3..];
    assert_eq!(
        tail[0],
        Signal::Reply(Reply {
            origin: clarp_kernel::turn::Origin::User,
            id: "r-1".to_string(),
            turn: 7,
            text: "Half a sen".to_string(),
            trace_id: None,
            tools: vec!["toolu_1".to_string()],
            backend_session: None,
        }),
        "what the agent had written is kept, with the tool it had called"
    );
    let on_it = Some("r-1".to_string());
    // What becomes of a tool that never came back follows from how the turn ended:
    // the Host says it, not this reader.
    assert!(
        matches!(&tail[1], Signal::Tool(call) if call.status == ToolStatus::Running && call.reply == on_it),
        "the tool's use begins on the reply"
    );
    assert_eq!(
        tail[2],
        Signal::Ended(RunOutcome::Interrupted {
            reason: "claude was ended by signal 15".to_string()
        })
    );
}

#[test]
fn a_turn_is_started_with_the_message_on_standard_input() {
    let spec = TurnSpec {
        agent_id: "a1".to_string(),
        session: "maximus".to_string(),
        turn: 1,
        attempt: 1,
        trace_id: Some("trace-one".to_string()),
        takeover: None,
        cwd: PathBuf::from("/work"),
        prompt: "say \"hi\"\nplease".to_string(),
        backend_session: None,
        new_session: None,
        model: Some("opus".to_string()),
        effort: Some(String::new()),
        identity: None,
        told: None,
    };
    let fresh = Claude::new().launch(&spec);
    assert_eq!(fresh.program, "claude");
    assert!(
        fresh
            .args
            .windows(2)
            .any(|pair| pair == ["--model", "opus"])
    );
    assert!(
        fresh
            .args
            .windows(2)
            .any(|pair| pair == ["--thinking-display", "summarized"]),
        "what the model thinks comes in words"
    );
    assert!(
        !fresh
            .args
            .iter()
            .any(|arg| arg == "--resume" || arg == "--effort"),
        "what is not set is not passed"
    );
    assert_eq!(
        fresh.env,
        vec![
            (SESSION_ENV.to_string(), "maximus".to_string()),
            (crate::MANAGED_CLAUDE_ENV.into(), "1".into())
        ]
    );
    assert_eq!(fresh.stdin.last(), Some(&b'\n'));
    assert_eq!(
        fresh.stdin.iter().filter(|byte| **byte == b'\n').count(),
        1,
        "the message is one line, whatever it contains"
    );
    let sent: Value = serde_json::from_slice(&fresh.stdin).unwrap();
    assert_eq!(sent["uuid"], "5905c1ea-7df9-5e20-9081-547464dcda44");
    assert_eq!(sent["message"]["content"][0]["text"], "say \"hi\"\nplease");
    assert_eq!(
        sent["message"]["content"].as_array().unwrap().len(),
        1,
        "a Host that tells nothing sends the user's words and no more"
    );
    assert!(!fresh.args.iter().any(|arg| arg == "--append-system-prompt"));

    let attempt_uuid = |attempt| {
        let launch = Claude::new().launch(&TurnSpec {
            attempt,
            backend_session: Some("sess-1".into()),
            ..spec.clone()
        });
        assert!(
            launch
                .args
                .windows(2)
                .any(|pair| pair == ["--resume", "sess-1"])
        );
        let line: Value = serde_json::from_slice(&launch.stdin).unwrap();
        line["uuid"].as_str().unwrap().to_owned()
    };
    let second = attempt_uuid(2);
    assert_ne!(second, sent["uuid"]);
    assert_ne!(attempt_uuid(3), second);
    assert_eq!(
        attempt_uuid(2),
        second,
        "a retry keeps its name across restart"
    );
    let history = [
        json!({"type":"user","uuid":sent["uuid"]}).to_string(),
        json!({"type":"assistant","uuid":"prior-answer"}).to_string(),
        json!({"type":"user","uuid":second}).to_string(),
    ]
    .join("\n");
    let facts = takeover::claude_facts(Some(&history), &second);
    assert!(facts.found && !facts.answered);
    let takeover =
        takeover::claude_input(facts, false, "first".into(), second.clone()).unwrap();
    let launch = Claude::new().launch(&TurnSpec {
        backend_session: Some("sess-1".into()),
        takeover: Some(takeover),
        ..spec.clone()
    });
    assert!(
        launch
            .args
            .windows(2)
            .any(|pair| pair == ["--resume-session-at", "prior-answer"])
    );
    assert!(
        launch
            .args
            .windows(2)
            .any(|pair| pair == ["--resume-drops-turn", &second])
    );

    // Who the agent is goes where it holds for the whole conversation; what holds for
    // this turn goes after the user's words, marked as the Host's.
    let told = Claude::new().launch(&TurnSpec {
        identity: Some("You are Maximus. Personality: exact.".to_string()),
        told: Some(told::Turn {
            persona: "Maximus".to_string(),
            spoken: Some(told::Sound {
                humanness: 0,
                tags: false,
                narration: 1,
            }),
            call: Some(
                "[Group call] You are Maximus, on a voice call with the user.".to_string(),
            ),
            text_ack: false,
            intention: None,
            ..told::Turn::default()
        }),
        ..spec.clone()
    });
    let identity = [
        "--append-system-prompt",
        "You are Maximus. Personality: exact.",
    ];
    assert!(told.args.windows(2).any(|pair| pair == identity));
    assert_eq!(
        told.stdin.iter().filter(|byte| **byte == b'\n').count(),
        1,
        "still one line"
    );
    let sent: Value = serde_json::from_slice(&told.stdin).unwrap();
    let content = sent["message"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(
        content[0]["text"], "say \"hi\"\nplease",
        "the user's words first"
    );
    let said = content[1]["text"].as_str().unwrap();
    assert!(said.starts_with("<system-reminder>\nYou are running inside Clarp."));
    assert!(said.ends_with("\n</system-reminder>"));
    assert!(said.contains("This turn belongs to Maximus (Clarp session maximus)."));
    assert!(said.contains("<speak>") && said.contains("Humanness: 0/10."));
    assert!(said.contains("Narration level: milestones."));
    // The header of a call the turn is a part of comes after everything else.
    assert!(
        said.ends_with("\n\n[Group call] You are Maximus, on a voice call with the user.\n</system-reminder>"),
        "{said}"
    );
    let silent = Claude::new().launch(&TurnSpec {
        told: Some(told::Turn {
            persona: "Maximus".to_string(),
            spoken: None,
            call: None,
            text_ack: false,
            intention: None,
            ..told::Turn::default()
        }),
        ..spec.clone()
    });
    let sent: Value = serde_json::from_slice(&silent.stdin).unwrap();
    let said = sent["message"]["content"][1]["text"].as_str().unwrap();
    assert!(said.contains("This turn belongs to Maximus") && !said.contains("<speak>"));

    // A primed plain text turn emits zero `<system-reminder>` block.
    let primed_plain = Claude::new().launch(&TurnSpec {
        told: Some(told::Turn {
            persona: "Maximus".to_string(),
            include_guidance: false,
            include_whose: false,
            ..told::Turn::default()
        }),
        ..spec.clone()
    });
    let sent: Value = serde_json::from_slice(&primed_plain.stdin).unwrap();
    let content = sent["message"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1, "no system-reminder on primed plain turn");
    assert_eq!(content[0]["text"], "say \"hi\"\nplease");

    // A primed voice turn emits voice directives without repeating guidance or whose.
    let primed_voice = Claude::new().launch(&TurnSpec {
        told: Some(told::Turn {
            persona: "Maximus".to_string(),
            spoken: Some(told::Sound::default()),
            include_guidance: false,
            include_whose: false,
            ..told::Turn::default()
        }),
        ..spec.clone()
    });
    let sent: Value = serde_json::from_slice(&primed_voice.stdin).unwrap();
    let content = sent["message"]["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    let said = content[1]["text"].as_str().unwrap();
    assert!(said.starts_with("<system-reminder>\nThis turn arrived via"));
    assert!(said.contains("<speak>"));
    assert!(!said.contains("You are running inside Clarp."));
    assert!(!said.contains("This turn belongs to"));

    let named = Claude::new().launch(&TurnSpec {
        new_session: Some("conv-1".to_string()),
        ..spec.clone()
    });
    assert!(
        named
            .args
            .windows(2)
            .any(|pair| pair == ["--session-id", "conv-1"]),
        "a first turn starts the session under the name the Host chose"
    );
    for (plan, expected) in [
        (
            Input::ClaudeResume {
                first: "the first message".to_string(),
                resume_at: "previous-uuid".to_string(),
                drops_turn: "first-uuid".to_string(),
            },
            [
                Some(["--resume", "sess-1"]),
                Some(["--resume-session-at", "previous-uuid"]),
                Some(["--resume-drops-turn", "first-uuid"]),
            ],
        ),
        (
            Input::ClaudeFresh {
                first: "the first message".to_string(),
            },
            [Some(["--session-id", "conv-new"]), None, None],
        ),
    ] {
        let launch = Claude::new().launch(&TurnSpec {
            backend_session: Some("sess-1".to_string()),
            new_session: Some("conv-new".to_string()),
            takeover: Some(plan),
            told: Some(told::Turn {
                persona: "Maximus".to_string(),
                spoken: None,
                call: None,
                text_ack: false,
                intention: None,
                ..told::Turn::default()
            }),
            ..spec.clone()
        });
        for pair in expected.into_iter().flatten() {
            assert!(launch.args.windows(2).any(|window| window == pair));
        }
        assert_eq!(
            launch.args.iter().any(|arg| arg == "--resume"),
            expected[1].is_some()
        );
        assert_eq!(
            launch.stdin.iter().filter(|byte| **byte == b'\n').count(),
            1
        );
        let input: Value = serde_json::from_slice(&launch.stdin).unwrap();
        assert_eq!(
            input["message"]["content"],
            json!([
                {"type": "text", "text": "the first message"},
                {"type": "text", "text": spec.prompt},
            ])
        );
        assert!(launch.args.windows(2).any(|pair| {
            pair[0] == "--append-system-prompt" && pair[1].contains("<system-reminder>")
        }));
    }
    let resumed = Claude::with_program("/opt/claude").launch(&TurnSpec {
        backend_session: Some("sess-1".to_string()),
        new_session: Some("conv-1".to_string()),
        ..spec
    });
    assert!(
        !resumed.args.iter().any(|arg| arg == "--session-id"),
        "a session that exists is continued, not named again"
    );
    assert_eq!(resumed.program, "/opt/claude");
    assert!(
        resumed
            .args
            .windows(2)
            .any(|pair| pair == ["--resume", "sess-1"])
    );
}

#[test]
fn one_question_is_asked_of_claude_code_outside_every_conversation() {
    let claude = Claude::with_program("/opt/claude");
    let question = crate::Question {
        prompt: "Whom is this for?".to_string(),
        model: Some("sonnet".to_string()),
        effort: Some("low".to_string()),
    };
    let launch = claude.once(&question).unwrap();
    assert_eq!(launch.program, "/opt/claude");
    assert_eq!(
        launch.args,
        [
            "-p",
            "--dangerously-skip-permissions",
            "--no-session-persistence",
            "--strict-mcp-config",
            "--model",
            "sonnet",
            "--effort",
            "low"
        ]
    );
    assert_eq!(launch.stdin, b"Whom is this for?");
    let plain = crate::Question::default();
    assert_eq!(claude.once(&plain).unwrap().args.len(), 4);
    // What it prints is its answer, as it is.
    assert_eq!(
        claude.answered(" {\"a\": 1}\n"),
        Ok(" {\"a\": 1}\n".to_string())
    );
}
