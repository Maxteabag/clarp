//! Both picker entries use the same executable and native session store.
use crate::{
    Backend, ErrorTail, Interpreter, Launch, LiveReply, Question, SESSION_ENV, Signal, TurnSpec,
    shorten,
};
use clarp_kernel::conversation::{Reply, ToolCall, ToolStatus};
use clarp_kernel::live::Glimpse;
use clarp_kernel::turn::{Activity, RunOutcome};
use clarp_kernel::usage::ProviderUse;
use clarp_kernel::{opencode as rules, python, told};
use clarp_spool::{Entry, Record, ShimEvent};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub struct OpenCode(pub &'static str, pub String);

fn live() -> bool {
    std::env::var("CLARP_OPENCODE_LIVE").as_deref() != Ok("0")
}
fn permissions() -> (String, String) {
    let raw = std::env::var("OPENCODE_PERMISSION").unwrap_or_default();
    (
        "OPENCODE_PERMISSION".into(),
        rules::permissions(&raw).to_string(),
    )
}

impl Backend for OpenCode {
    fn id(&self) -> &'static str {
        self.0
    }

    fn supports_conversation_fork(&self) -> bool {
        true
    }

    fn apply_conversation_fork(
        &self,
        launch: &mut Launch,
        first_turn: bool,
        _fork_session: &str,
        _edit_guard: &str,
    ) {
        // Enforce read-only permissions via OPENCODE_PERMISSION (issue 891).
        let readonly = r#"{"edit":"deny","write":"deny","bash":"deny"}"#.to_owned();
        if let Some((_, val)) = launch
            .env
            .iter_mut()
            .find(|(k, _)| k == "OPENCODE_PERMISSION")
        {
            *val = readonly;
        } else {
            launch
                .env
                .push(("OPENCODE_PERMISSION".to_owned(), readonly));
        }
        if first_turn {
            if let Some(pos) = launch
                .args
                .iter()
                .position(|arg| arg == "--session" || arg == "-s")
            {
                let insert_at = (pos + 2).min(launch.args.len());
                launch.args.insert(insert_at, "--fork".to_owned());
            } else if !launch.stdin.is_empty()
                && let Ok(mut payload) = serde_json::from_slice::<Value>(&launch.stdin)
                && let Some(obj) = payload.as_object_mut()
            {
                obj.insert("fork".to_owned(), Value::Bool(true));
                launch.stdin = payload.to_string().into_bytes();
            }
        }
    }
    fn runs_through(&self) -> Option<&'static str> {
        (self.0 == "deepseek").then_some("opencode")
    }
    fn efforts(&self) -> &'static [&'static str] {
        rules::EFFORTS
    }
    /// As words for a turn of the agent's kept `opencode serve`, which says on its lane when it
    /// takes them (issue 784). A turn on its own server never says so, and takes none.
    fn steers(&self) -> crate::Steers {
        crate::Steers::Words
    }
    fn message_most(&self) -> Option<usize> {
        (!live()).then_some(60 * 1024)
    }
    fn launch(&self, spec: &TurnSpec) -> Launch {
        let session = spec.backend_session.as_deref().unwrap_or("");
        let model = spec.model.as_deref().unwrap_or("");
        let effort = spec.effort.as_deref().unwrap_or("");
        let prompt = spec.told.as_ref().map_or_else(
            || spec.prompt.clone(),
            |t| {
                let head = t.at_head(&spec.session);
                told::headed(&head, None, &spec.prompt)
            },
        );
        let env = vec![(SESSION_ENV.into(), spec.session.clone()), permissions()];
        if live() {
            return Launch {
                program: "clarp-shim".into(),
                args: vec!["opencode-turn".into(), self.1.clone()],
                prompt_as_file: false,
                before_stop: Some(("SIGUSR1", 3000)),
                env,
                stdin: json!({"model":model,"effort":effort,"prompt":prompt,"session":session})
                    .to_string()
                    .into_bytes(),
            };
        }
        let mut args = rules::command(session, model, effort, true);
        args.push(prompt);
        Launch {
            program: self.1.clone(),
            prompt_as_file: false,
            before_stop: None,
            args,
            env,
            stdin: Vec::new(),
        }
    }
    fn interpreter(&self, turn: u64, name: &str) -> Box<dyn Interpreter> {
        Box::new(Stream {
            turn,
            name: name.into(),
            ..Stream::default()
        })
    }
    fn once(&self, q: &Question) -> Option<Launch> {
        let mut args = rules::command(
            "",
            q.model.as_deref().unwrap_or(""),
            q.effort.as_deref().unwrap_or(""),
            false,
        );
        args.push(q.prompt.clone());
        Some(Launch {
            program: self.1.clone(),
            prompt_as_file: false,
            before_stop: None,
            args,
            env: vec![permissions()],
            stdin: Vec::new(),
        })
    }
    fn answered(&self, s: &str) -> Result<String, String> {
        Ok(rules::answer(s))
    }
}

#[derive(Default)]
struct Stream {
    turn: u64,
    name: String,
    bound: bool,
    ended: bool,
    run_failed: bool,
    /// The model the turn's answers named, once one did.
    model: Option<String>,
    lines: BTreeMap<String, i64>,
    step: u64,
    /// The replies a step has written so far: its words before each of its calls are one.
    part: u64,
    assistant: BTreeSet<String>,
    /// OpenCode's own compactions of its context ([`rules::compaction`]): messages whose words
    /// are its summary for itself, which are told as a compaction and never filed as a reply.
    compactions: BTreeSet<String>,
    types: BTreeMap<String, String>,
    texts: BTreeMap<String, String>,
    order: Vec<String>,
    /// What each text part has written into a reply so far, whole. OpenCode tells a text part
    /// whole once more when it ends, and that can come after the call its words announced has
    /// begun (opencode/big-pickle, 25 Nov 2026): those words are written already, and only
    /// words beyond them are new (issue 858).
    filed: BTreeMap<String, String>,
    tools: BTreeMap<String, ToolCall>,
    tokens: Option<(u64, u64)>,
    cost: Option<f64>,
    message_providers: BTreeMap<String, Option<String>>,
    message_charges: BTreeMap<String, Charges>,
    charged_parts: BTreeSet<String>,
    errors: Vec<String>,
    stderr: ErrorTail,
}

pub(crate) fn tool_name(name: &str) -> &str {
    match name {
        "bash" => "Bash",
        "read" => "Read",
        "edit" => "Edit",
        "write" => "Write",
        "glob" => "Glob",
        "grep" => "Grep",
        "webfetch" => "WebFetch",
        "websearch" => "WebSearch",
        "todowrite" => "TodoWrite",
        "skill" => "Skill",
        "" => "tool",
        other => other,
    }
}

#[path = "opencode_stream.rs"]
mod stream;
use stream::Charges;
