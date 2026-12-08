//! A tool whose every move is scripted: for tests, for the simulator, and for trying a Host
//! without spending a token.
//!
//! The tool prints lines. A line that is a JSON object is an instruction; any other line is
//! text of the reply.
//!
//! | line | means |
//! |---|---|
//! | `{"session": "s1"}` | the tool's own session is `s1` |
//! | `{"say": "text"}` | more of the reply being written |
//! | `{"reply": "text"}` | a whole reply |
//! | `{"tool": "Bash", "id": "t1", "input": {...}}` | a tool call starts |
//! | `{"done": "t1", "output": "...", "error": false}` | a tool call ends |
//! | `{"activity": "thinking"}` | thinking, responding, waiting or compacting |
//! | `{"fail": "why"}` | the turn fails, whatever the exit code |
//! | `{"fail": "why", "out_until_ms": 1800000000000}` | and the account is out until then |
//! | `{"answered": true}` | the tool's end of the turn, before its process ends: whole unless failed or a call runs |

use std::collections::BTreeMap;

use clarp_kernel::conversation::{Reply, ToolCall, ToolStatus};
use clarp_kernel::live::Glimpse;
use clarp_kernel::turn::{Activity, RunOutcome};
use clarp_spool::{Entry, Record, ShimEvent};
use serde_json::Value;

use crate::{Backend, ErrorTail, Interpreter, Launch, LiveReply, SESSION_ENV, Signal, TurnSpec};

/// What the ids of the scripted tool's live items begin with.
const SHOWN: &str = "sc";

pub struct Scripted {
    program: String,
    args: Vec<String>,
}

impl Scripted {
    /// A tool that reads the message and does what `program` does with it.
    pub fn new(program: impl Into<String>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
        }
    }

    /// A tool that answers every message with the message's first line. A message that begins
    /// with `sleep` and a number of seconds is answered after that long, which is how a test
    /// gets a turn that is still running when it wants one. A whole number of seconds is slept
    /// one at a time, and only while the folder the tool was started in is there: a test's
    /// tool ends when the test's place is gone, and leaves nothing running behind it.
    pub fn echo() -> Self {
        let script = "IFS= read -r message; here=$(pwd); \
            case \"$message\" in sleep\\ [0-9]*) seconds=\"${message#sleep }\"; \
            case \"$seconds\" in *[!0-9]*) sleep \"$seconds\";; \
            *) while [ \"$seconds\" -gt 0 ] && [ -d \"$here\" ]; do sleep 1; seconds=$((seconds - 1)); done;; \
            esac;; esac; \
            printf '%s\\n' \"$message\"";
        Self::new("sh", vec!["-c".to_string(), script.to_string()])
    }
}

impl Backend for Scripted {
    fn id(&self) -> &'static str {
        "scripted"
    }

    fn supports_conversation_fork(&self) -> bool {
        true
    }

    fn apply_conversation_fork(
        &self,
        launch: &mut Launch,
        first_turn: bool,
        fork_session: &str,
        edit_guard: &str,
    ) {
        if first_turn {
            launch.args.extend([
                "--fork-session".to_owned(),
                "--session-id".to_owned(),
                fork_session.to_owned(),
            ]);
        }
        launch
            .args
            .extend(["--settings".to_owned(), edit_guard.to_owned()]);
    }

    fn launch(&self, spec: &TurnSpec) -> Launch {
        let mut stdin = spec.prompt.clone().into_bytes();
        stdin.push(b'\n');
        Launch {
            prompt_as_file: false,
            before_stop: None,
            program: self.program.clone(),
            args: self.args.clone(),
            env: vec![(SESSION_ENV.to_string(), spec.session.clone())],
            stdin,
        }
    }

    fn interpreter(&self, turn: u64, name: &str) -> Box<dyn Interpreter> {
        Box::new(ScriptedInterpreter::new(turn, name))
    }

    fn ends_turn(&self, line: &str) -> bool {
        serde_json::from_str::<Value>(line).is_ok_and(|line| line.get("answered").is_some())
    }
}

pub struct ScriptedInterpreter {
    turn: u64,
    /// The turn's own name, for the ids of its replies.
    name: String,
    draft: String,
    replies: u32,
    tools: BTreeMap<String, ToolCall>,
    failure: Option<String>,
    out_until_ms: Option<i64>,
    stderr: ErrorTail,
    ended: bool,
}

impl ScriptedInterpreter {
    pub fn new(turn: u64, name: &str) -> Self {
        Self {
            turn,
            name: name.to_string(),
            draft: String::new(),
            replies: 0,
            tools: BTreeMap::new(),
            failure: None,
            out_until_ms: None,
            stderr: ErrorTail::default(),
            ended: false,
        }
    }

    fn reply_id(&self) -> String {
        format!("r-{}-{}", self.name, self.replies + 1)
    }

    fn say(&mut self, text: &str, out: &mut Vec<Signal>) {
        if !self.draft.is_empty() {
            self.draft.push('\n');
        }
        self.draft.push_str(text);
        out.push(Signal::Live(LiveReply {
            id: self.reply_id(),
            text: self.draft.clone(),
        }));
        // And for those who watch the turn: the message as an item that grows.
        out.push(Signal::Glimpse(Glimpse::Message {
            id: format!("{SHOWN}:{}", self.reply_id()),
            text: self.draft.clone(),
            row: Some(self.reply_id()),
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
        let instruction = match serde_json::from_str::<Value>(line) {
            Ok(Value::Object(instruction)) => instruction,
            _ => return self.say(line, out),
        };
        let text = |name: &str| instruction.get(name).and_then(Value::as_str);
        if let Some(session) = text("session") {
            out.push(Signal::Bound {
                backend_session: session.to_string(),
            });
        }
        if let Some(more) = text("say") {
            self.say(more, out);
        }
        if let Some(whole) = text("reply") {
            self.settle(out);
            self.draft = whole.to_string();
            self.settle(out);
        }
        if let Some(name) = text("tool") {
            self.settle(out);
            let id = text("id").unwrap_or(name).to_string();
            let call = ToolCall {
                origin: clarp_kernel::turn::Origin::User,
                id: id.clone(),
                turn: self.turn,
                name: name.to_string(),
                input: instruction.get("input").cloned().unwrap_or(Value::Null),
                status: ToolStatus::Running,
                output: None,
                started_at_ms: t,
                ended_at_ms: None,
                ..ToolCall::default()
            };
            self.tools.insert(id.clone(), call.clone());
            out.push(Signal::Moved(Activity::Tool {
                name: name.to_string(),
            }));
            out.push(Signal::Glimpse(Glimpse::Tool {
                id: format!("{SHOWN}:{id}"),
                call_id: id,
                name: name.to_string(),
                input: call.input.clone(),
                whole: true,
            }));
            out.push(Signal::Tool(call));
        }
        if let Some(call) = text("done").and_then(|id| self.tools.get_mut(id)) {
            let failed = instruction
                .get("error")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            call.status = if failed {
                ToolStatus::Error
            } else {
                ToolStatus::Ok
            };
            call.output = Some(text("output").unwrap_or("").to_string());
            call.ended_at_ms = Some(t);
            out.push(Signal::Glimpse(Glimpse::Returned {
                id: format!("{SHOWN}:{}", call.id),
                content: Value::String(text("output").unwrap_or("").to_string()),
                failed,
                exit_code: None,
            }));
            out.push(Signal::Tool(call.clone()));
            out.push(Signal::Moved(Activity::Thinking));
        }
        match text("activity") {
            Some("thinking") => out.push(Signal::Moved(Activity::Thinking)),
            Some("responding") => out.push(Signal::Moved(Activity::Responding)),
            Some("waiting") => out.push(Signal::Moved(Activity::Waiting)),
            Some("compacting") => out.push(Signal::Moved(Activity::Compacting)),
            _ => {}
        }
        if let Some(why) = text("fail") {
            self.failure = Some(why.to_string());
            self.out_until_ms = instruction.get("out_until_ms").and_then(Value::as_i64);
        }
        if instruction.get("answered").and_then(Value::as_bool) == Some(true) {
            self.settle(out);
            let running = self
                .tools
                .values()
                .any(|call| call.status == ToolStatus::Running);
            if self.failure.is_none() && !running {
                out.push(Signal::Answered);
            }
        }
    }
}

impl Interpreter for ScriptedInterpreter {
    fn on_record(&mut self, record: &Record, out: &mut Vec<Signal>) {
        match &record.entry {
            Entry::Out(line) => self.on_line(line, record.t, out),
            Entry::Err(line) => self.stderr.push(line),
            Entry::Shim(ShimEvent::Exited { code, signal }) if !self.ended => {
                self.ended = true;
                self.settle(out);
                if let Some(at_ms) = self.out_until_ms.filter(|_| self.failure.is_some()) {
                    out.push(Signal::OutUntil { at_ms });
                }
                let outcome = match (self.failure.take(), signal, code) {
                    (Some(reason), _, _) => RunOutcome::Failed { reason },
                    (None, Some(signal), _) => RunOutcome::Interrupted {
                        reason: format!("the tool was ended by signal {signal}"),
                    },
                    (None, None, Some(0)) => RunOutcome::Completed,
                    (None, None, code) => RunOutcome::Failed {
                        reason: self.stderr.text().unwrap_or_else(|| {
                            format!("the tool exited with code {}", code.unwrap_or(-1))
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

    fn read(lines: &[&str], code: Option<i32>, signal: Option<i32>) -> Vec<Signal> {
        let mut interpreter = ScriptedInterpreter::new(2, "2");
        let mut out = Vec::new();
        for (n, line) in lines.iter().enumerate() {
            let entry = Entry::Out((*line).to_string());
            interpreter.on_record(
                &Record {
                    t: n as i64 + 1,
                    entry,
                },
                &mut out,
            );
        }
        let gone = Entry::Shim(ShimEvent::Exited { code, signal });
        interpreter.on_record(
            &Record {
                t: 100,
                entry: gone,
            },
            &mut out,
        );
        out
    }

    #[test]
    fn a_script_becomes_the_turn_it_describes() {
        let signals = read(
            &[
                r#"{"session": "s1"}"#,
                "plain text is the reply",
                r#"{"say": "and so is this"}"#,
                r#"{"tool": "Bash", "id": "t1", "input": {"command": "ls"}}"#,
                r#"{"done": "t1", "output": "a.txt"}"#,
                r#"{"reply": "One file."}"#,
            ],
            Some(0),
            None,
        );
        let durable: Vec<Signal> = signals
            .into_iter()
            .filter(|signal| !matches!(signal, Signal::Live(_) | Signal::Glimpse(_)))
            .collect();
        assert_eq!(durable.len(), 8);
        assert_eq!(
            durable[0],
            Signal::Bound {
                backend_session: "s1".to_string()
            }
        );
        assert_eq!(
            durable[1],
            Signal::Reply(Reply {
                origin: clarp_kernel::turn::Origin::User,
                id: "r-2-1".to_string(),
                turn: 2,
                text: "plain text is the reply\nand so is this".to_string(),
                trace_id: None,
                ..Reply::default()
            })
        );
        assert!(matches!(&durable[3], Signal::Tool(call) if call.status == ToolStatus::Running));
        assert!(
            matches!(&durable[4], Signal::Tool(call) if call.status == ToolStatus::Ok && call.output.as_deref() == Some("a.txt"))
        );
        assert_eq!(
            durable[6],
            Signal::Reply(Reply {
                origin: clarp_kernel::turn::Origin::User,
                id: "r-2-2".to_string(),
                turn: 2,
                text: "One file.".to_string(),
                trace_id: None,
                ..Reply::default()
            })
        );
        assert_eq!(durable[7], Signal::Ended(RunOutcome::Completed));
    }

    #[test]
    fn a_script_can_fail_and_can_be_killed() {
        assert_eq!(
            read(&[r#"{"fail": "the model said no"}"#], Some(0), None),
            vec![Signal::Ended(RunOutcome::Failed {
                reason: "the model said no".to_string()
            })]
        );
        assert_eq!(
            read(&[], Some(2), None),
            vec![Signal::Ended(RunOutcome::Failed {
                reason: "the tool exited with code 2".to_string()
            })]
        );
        assert_eq!(
            read(&["half"], None, Some(9)).last(),
            Some(&Signal::Ended(RunOutcome::Interrupted {
                reason: "the tool was ended by signal 9".to_string()
            }))
        );
    }

    /// The echo tool, started in `place` and told `message`: its process, its message given.
    fn echoing(place: &std::path::Path, message: &str) -> std::process::Child {
        use std::io::Write as _;
        let tool = Scripted::echo();
        let mut child = std::process::Command::new(&tool.program)
            .args(&tool.args)
            .current_dir(place)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut given = child.stdin.take().unwrap();
        given.write_all(format!("{message}\n").as_bytes()).unwrap();
        child
    }

    /// What the tool answered, once it is over.
    fn answered(child: &mut std::process::Child) -> String {
        let mut said = String::new();
        std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut said).unwrap();
        said
    }

    #[test]
    fn the_echo_tool_stops_sleeping_when_the_directory_it_runs_in_is_gone() {
        use std::time::{Duration, Instant};
        let place = std::env::temp_dir().join(format!("scripted-sleep-{}", std::process::id()));
        std::fs::create_dir_all(&place).unwrap();

        // Half a second, which is no whole number, is slept as it is said.
        let begun = Instant::now();
        let mut half = echoing(&place, "sleep 0.5");
        assert!(half.wait().unwrap().success());
        assert!(
            begun.elapsed() >= Duration::from_millis(450),
            "{:?}",
            begun.elapsed()
        );
        assert_eq!(answered(&mut half), "sleep 0.5\n");

        // A minute is slept while the place is there, and no longer once it is gone.
        let mut child = echoing(&place, "sleep 60");
        std::thread::sleep(Duration::from_millis(1_500));
        assert!(
            child.try_wait().unwrap().is_none(),
            "it sleeps while its place is there"
        );
        std::fs::remove_dir_all(&place).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("the tool still sleeps after its place is gone");
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert!(status.success());
        assert_eq!(answered(&mut child), "sleep 60\n");
    }

    #[test]
    fn the_echo_tool_is_given_the_message_on_standard_input() {
        let launch = Scripted::echo().launch(&TurnSpec {
            agent_id: "a1".to_string(),
            session: "maximus".to_string(),
            turn: 1,
            attempt: 1,
            trace_id: None,
            takeover: None,
            cwd: std::path::PathBuf::from("/work"),
            prompt: "hello there".to_string(),
            backend_session: None,
            new_session: None,
            model: None,
            effort: None,
            identity: None,
            told: None,
        });
        assert_eq!(launch.program, "sh");
        assert_eq!(launch.stdin, b"hello there\n");
    }
}
