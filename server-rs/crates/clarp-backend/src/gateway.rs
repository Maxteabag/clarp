//! Native vendor-agnostic OpenAI-compatible `gateway` backend and spool interpreter.
//!
//! Turns for `"gateway"` execute natively inside `clarp-host`'s gateway lane over HTTP SSE
//! (`POST <base_url>/v1/chat/completions`) with Prompt Shield, Egress DLP auto-rerouting, and
//! Streamable HTTP MCP tool calls (zero raw bash/shell execution). The lane writes structured
//! JSON event lines into the turn's spool; [`GatewayInterpreter`] folds those records into
//! [`Signal`]s deterministically across restarts.

use std::collections::BTreeMap;

use clarp_kernel::conversation::{Notice, Reply, ToolCall, ToolStatus};
use clarp_kernel::live::Glimpse;
use clarp_kernel::turn::{Activity, RunOutcome};
use clarp_spool::{Entry, Record, ShimEvent};
use serde_json::{Value, json};

use crate::{Backend, ErrorTail, Interpreter, Launch, LiveReply, SESSION_ENV, Signal, TurnSpec};

/// Wire and configuration identifier for the native Rust gateway backend.
pub const ID: &str = "gateway";

/// The supported subset is empty on profiles without reasoning controls.
pub const EFFORTS: &[&str] = &["low", "medium", "high"];

/// Prefix for gateway live glimpse identifiers.
const SHOWN: &str = "gw";

/// Native OpenAI-compatible HTTP gateway backend.
pub struct Gateway;

impl Backend for Gateway {
    fn id(&self) -> &'static str {
        ID
    }

    fn efforts(&self) -> &'static [&'static str] {
        EFFORTS
    }

    fn launch(&self, spec: &TurnSpec) -> Launch {
        let payload = json!({
            "agent_id": spec.agent_id,
            "session": spec.session,
            "turn": spec.turn,
            "prompt": spec.prompt,
            "model": spec.model,
            "effort": spec.effort,
            "identity": spec.identity,
            "backend_session": spec.backend_session,
        });
        Launch {
            before_stop: None,
            program: "pod-gateway".to_string(),
            args: Vec::new(),
            env: vec![(SESSION_ENV.to_string(), spec.session.clone())],
            prompt_as_file: false,
            stdin: payload.to_string().into_bytes(),
        }
    }

    fn interpreter(&self, turn: u64, name: &str) -> Box<dyn Interpreter> {
        Box::new(GatewayInterpreter::new(turn, name))
    }

    fn ends_turn(&self, line: &str) -> bool {
        serde_json::from_str::<Value>(line)
            .ok()
            .and_then(|v| v.get("type").and_then(Value::as_str).map(str::to_owned))
            .is_some_and(|kind| kind == "answered")
    }
}

/// Deterministic fold over structured JSON spool lines produced by the native gateway lane.
pub struct GatewayInterpreter {
    turn: u64,
    name: String,
    draft: String,
    speech: Speech,
    replies: u32,
    notices: u32,
    tools: BTreeMap<String, ToolCall>,
    failure: Option<String>,
    stderr: ErrorTail,
    ended: bool,
}

enum Speech {
    Marked,
    Silent,
    AwaitingFinal,
    Final,
}

impl GatewayInterpreter {
    pub fn new(turn: u64, name: &str) -> Self {
        Self {
            turn,
            name: name.to_string(),
            draft: String::new(),
            speech: Speech::Marked,
            replies: 0,
            notices: 0,
            tools: BTreeMap::new(),
            failure: None,
            stderr: ErrorTail::default(),
            ended: false,
        }
    }

    fn reply_id(&self) -> String {
        format!("r-{}-{}", self.name, self.replies + 1)
    }

    fn append_delta(&mut self, delta: &str, out: &mut Vec<Signal>) {
        if delta.is_empty() {
            return;
        }
        self.draft.push_str(delta);
        let id = self.reply_id();
        out.push(Signal::Live(LiveReply {
            id: id.clone(),
            text: self.draft.clone(),
        }));
        out.push(Signal::Glimpse(Glimpse::Message {
            id: format!("{SHOWN}:{id}"),
            text: self.draft.clone(),
            row: Some(id),
        }));
    }

    fn settle(&mut self, out: &mut Vec<Signal>) {
        let text = std::mem::take(&mut self.draft);
        if text.trim().is_empty() {
            return;
        }
        let id = self.reply_id();
        self.replies += 1;
        out.push(Signal::Glimpse(Glimpse::Done {
            id: format!("{SHOWN}:{id}"),
        }));
        out.push(Signal::Reply(Reply {
            origin: clarp_kernel::turn::Origin::User,
            id,
            turn: self.turn,
            text,
            trace_id: None,
            ..Reply::default()
        }));
    }

    fn on_line(&mut self, line: &str, t: i64, out: &mut Vec<Signal>) {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let str_field = |key: &str| obj.get(key).and_then(Value::as_str);
        match str_field("type") {
            Some("session") => {
                if let Some(id) = str_field("id").filter(|s| !s.is_empty()) {
                    out.push(Signal::Bound {
                        backend_session: id.to_string(),
                    });
                }
            }
            Some("model") => {
                // Re-evaluate on every profile change, including DLP reroutes.
                self.speech = match obj.get("managed_speech").and_then(Value::as_bool) {
                    Some(false) => Speech::Silent,
                    Some(true) => Speech::AwaitingFinal,
                    None => Speech::Marked,
                };
                if let Some(model) = str_field("model").filter(|s| !s.is_empty()) {
                    out.push(Signal::Model(model.to_string()));
                }
            }
            Some("activity") => match str_field("activity") {
                Some("thinking") => out.push(Signal::Moved(Activity::Thinking)),
                Some("responding") => out.push(Signal::Moved(Activity::Responding)),
                Some("waiting") => out.push(Signal::Moved(Activity::Waiting)),
                _ => {}
            },
            Some("delta") => {
                if let Some(text) = str_field("text") {
                    self.append_delta(text, out);
                }
            }
            Some("reply") => {
                if let Some(text) = str_field("text") {
                    self.settle(out);
                    self.draft = text.to_string();
                    self.settle(out);
                }
            }
            Some("notice") => {
                let code = str_field("code").unwrap_or("gateway_notice").to_string();
                let text = str_field("text").unwrap_or_default().to_string();
                if !text.is_empty() {
                    self.notices += 1;
                    out.push(Signal::Notice(Notice {
                        id: format!("n-{}-{}", self.name, self.notices),
                        turn: Some(self.turn),
                        code,
                        text,
                        trace_id: None,
                        kind: None,
                    }));
                }
            }
            Some("tool_start") => {
                self.settle(out);
                let name = str_field("name").unwrap_or("mcp_tool").to_string();
                let id = str_field("id").unwrap_or(&name).to_string();
                let input = obj.get("input").cloned().unwrap_or(Value::Null);
                let call = ToolCall {
                    origin: clarp_kernel::turn::Origin::User,
                    id: id.clone(),
                    turn: self.turn,
                    name: name.clone(),
                    input: input.clone(),
                    status: ToolStatus::Running,
                    output: None,
                    started_at_ms: t,
                    ended_at_ms: None,
                    ..ToolCall::default()
                };
                self.tools.insert(id.clone(), call.clone());
                out.push(Signal::Moved(Activity::Tool { name: name.clone() }));
                out.push(Signal::Glimpse(Glimpse::Tool {
                    id: format!("{SHOWN}:{id}"),
                    call_id: id,
                    name,
                    input,
                    whole: true,
                }));
                out.push(Signal::Tool(call));
            }
            Some("tool_done") => {
                let Some(id) = str_field("id") else { return };
                let Some(call) = self.tools.get_mut(id) else {
                    return;
                };
                let failed = obj.get("error").and_then(Value::as_bool).unwrap_or(false);
                let output = crate::shorten(
                    str_field("output").unwrap_or_default(),
                    crate::TOOL_OUTPUT_KEPT,
                );
                call.status = if failed {
                    ToolStatus::Error
                } else {
                    ToolStatus::Ok
                };
                call.output = Some(output.clone());
                call.ended_at_ms = Some(t);
                out.push(Signal::Glimpse(Glimpse::Returned {
                    id: format!("{SHOWN}:{}", call.id),
                    content: Value::String(output),
                    failed,
                    exit_code: None,
                }));
                out.push(Signal::Tool(call.clone()));
                out.push(Signal::Moved(Activity::Thinking));
            }
            Some("usage") => {
                let tokens_in = obj.get("tokens_in").and_then(Value::as_u64).unwrap_or(0);
                let tokens_out = obj.get("tokens_out").and_then(Value::as_u64).unwrap_or(0);
                if tokens_in > 0 || tokens_out > 0 {
                    out.push(Signal::Usage {
                        tokens_in,
                        tokens_out,
                    });
                }
            }
            Some("error") => {
                if let Some(reason) = str_field("reason").filter(|s| !s.is_empty()) {
                    self.failure = Some(reason.to_string());
                }
            }
            Some("answered") => {
                if matches!(self.speech, Speech::AwaitingFinal) && self.failure.is_none() {
                    self.speech = Speech::Final;
                }
                self.settle(out);
                let running = self
                    .tools
                    .values()
                    .any(|call| call.status == ToolStatus::Running);
                if self.failure.is_none() && !running {
                    out.push(Signal::Answered);
                }
            }
            _ => {}
        }
    }
}

impl Interpreter for GatewayInterpreter {
    fn speech_text<'a>(&self, reply: &'a str) -> std::borrow::Cow<'a, str> {
        use std::borrow::Cow;
        match self.speech {
            Speech::Silent | Speech::AwaitingFinal => Cow::Borrowed(""),
            // Plain completions do not necessarily know the Host's markup.
            // Never widen marked speech to include screen-only material.
            Speech::Final if !reply.contains('<') => Cow::Owned(format!("<speak>{reply}</speak>")),
            Speech::Final | Speech::Marked => Cow::Borrowed(reply),
        }
    }

    fn on_record(&mut self, record: &Record, out: &mut Vec<Signal>) {
        match &record.entry {
            Entry::Out(line) => self.on_line(line, record.t, out),
            Entry::Err(line) => self.stderr.push(line),
            Entry::Shim(ShimEvent::Exited { code, signal }) if !self.ended => {
                self.ended = true;
                self.settle(out);
                let outcome = match (self.failure.take(), signal, code) {
                    (Some(reason), _, _) => RunOutcome::Failed { reason },
                    (None, Some(sig), _) => RunOutcome::Interrupted {
                        reason: format!("the gateway turn was interrupted by signal {sig}"),
                    },
                    (None, None, Some(0)) => RunOutcome::Completed,
                    (None, None, code) => RunOutcome::Failed {
                        reason: self.stderr.text().unwrap_or_else(|| {
                            format!("the gateway turn exited with code {}", code.unwrap_or(-1))
                        }),
                    },
                };
                out.push(Signal::Ended(outcome));
            }
            Entry::Shim(_) | Entry::Hook { .. } => {}
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn interpret(lines: &[&str], code: Option<i32>) -> Vec<Signal> {
        let mut interp = GatewayInterpreter::new(3, "turn-3");
        let mut out = Vec::new();
        for (idx, line) in lines.iter().enumerate() {
            interp.on_record(
                &Record {
                    t: idx as i64 + 1,
                    entry: Entry::Out((*line).to_string()),
                },
                &mut out,
            );
        }
        interp.on_record(
            &Record {
                t: 99,
                entry: Entry::Shim(ShimEvent::Exited { code, signal: None }),
            },
            &mut out,
        );
        out
    }

    #[test]
    fn managed_speech_follows_the_last_profile_and_only_the_final_reply() {
        let mut gateway = GatewayInterpreter::new(1, "test");
        let mut out = Vec::new();
        let marked = "<speak>Hello</speak> Screen only.";
        assert_eq!(gateway.speech_text("Hello"), "Hello");
        let europe = r#"{"type":"model","model":"europe","managed_speech":true}"#;
        let local = r#"{"type":"model","model":"local","managed_speech":false}"#;
        let end = r#"{"type":"answered"}"#;
        gateway.on_line(europe, 1, &mut out);
        assert_eq!(gateway.speech_text(marked), "");
        gateway.on_line(end, 2, &mut out);
        assert_eq!(gateway.speech_text("Hello"), "<speak>Hello</speak>");
        assert_eq!(gateway.speech_text(marked), marked);
        gateway.on_line(europe, 3, &mut out);
        gateway.on_line(local, 4, &mut out);
        gateway.on_line(end, 5, &mut out);
        assert_eq!(gateway.speech_text(marked), "");
        assert_eq!(gateway.speech_text("Hello"), "");
    }

    #[test]
    fn gateway_interpreter_folds_streaming_deltas_dlp_notice_tools_and_usage() {
        let signals = interpret(
            &[
                r#"{"type":"session","id":"gw-sess-1"}"#,
                r#"{"type":"model","model":"pod-private"}"#,
                r#"{"type":"notice","code":"dlp_rerouted","text":"Sensitive data detected; routed to pod-private."}"#,
                r#"{"type":"tool_start","id":"call_1","name":"lookup_crm","input":{"q":"acme"}}"#,
                r#"{"type":"tool_done","id":"call_1","output":"{\"status\":\"ok\"}","error":false}"#,
                r#"{"type":"delta","text":"Hello "}"#,
                r#"{"type":"delta","text":"world!"}"#,
                r#"{"type":"usage","tokens_in":120,"tokens_out":45}"#,
                r#"{"type":"answered"}"#,
            ],
            Some(0),
        );
        assert!(signals.iter().any(|s| matches!(
            s,
            Signal::Bound { backend_session } if backend_session == "gw-sess-1"
        )));
        assert!(signals.iter().any(|s| matches!(
            s,
            Signal::Model(m) if m == "pod-private"
        )));
        assert!(signals.iter().any(|s| matches!(
            s,
            Signal::Notice(n) if n.code == "dlp_rerouted"
        )));
        assert!(signals.iter().any(|s| matches!(
            s,
            Signal::Tool(c) if c.id == "call_1" && c.status == ToolStatus::Ok
        )));
        assert!(signals.iter().any(|s| matches!(
            s,
            Signal::Reply(r) if r.text == "Hello world!"
        )));
        assert!(signals.iter().any(|s| matches!(
            s,
            Signal::Usage { tokens_in: 120, tokens_out: 45 }
        )));
        assert!(signals.iter().any(|s| matches!(s, Signal::Answered)));
        assert_eq!(signals.last(), Some(&Signal::Ended(RunOutcome::Completed)));
    }

    #[test]
    fn gateway_interpreter_handles_error_events() {
        let signals = interpret(&[r#"{"type":"error","reason":"upstream 502"}"#], Some(1));
        assert_eq!(
            signals.last(),
            Some(&Signal::Ended(RunOutcome::Failed {
                reason: "upstream 502".to_string()
            }))
        );
    }
}
