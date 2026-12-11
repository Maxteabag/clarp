//! Codex, run for one turn as `codex exec --json`.
//!
//! One process per turn: the message goes in on standard input, and Codex prints one JSON
//! object per line until the turn is over and then exits. A turn that continues a conversation
//! is `codex exec resume <thread>`. Codex names its thread itself, in its first line; the Host
//! cannot choose the name, so it learns it there and resumes it from then on.
//!
//! The stream, as codex-cli 0.167.1 prints it (the fixtures in `tests/fixtures` are recordings):
//!
//! ```text
//! {"type":"thread.started","thread_id":"…"}
//! {"type":"turn.started"}
//! {"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"…","status":"in_progress",…}}
//! {"type":"item.completed","item":{"id":"item_0","type":"command_execution","aggregated_output":"…","exit_code":0,"status":"completed"}}
//! {"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"…"}}
//! {"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1,…}}
//! ```
//!
//! An item's id counts from `item_0` in every turn, so the ids of what a turn puts into the
//! conversation are built from the turn's own name. A turn that fails says so with `turn.failed`
//! (and an `error` line) and exits with 1. An item of type `error` is not a failure: it is
//! Codex remarking on its own configuration, and it is left out.


mod interpreter;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use clarp_kernel::told;
use serde_json::Value;

use crate::own_provider::OwnProvider;
use crate::{Apart, Backend, Interpreter, Launch, Question, Reading, SESSION_ENV, TurnSpec};

pub use interpreter::CodexInterpreter;

/// How much of what a tool gave back is kept with the call.
const MAX_TOOL_OUTPUT: usize = crate::TOOL_OUTPUT_KEPT;
/// The variable that names Codex's own directory.
pub const CODEX_HOME: &str = "CODEX_HOME";

/// Every `codex exec` runs without Codex's analytics. With them, Codex sends its events after
/// `turn.completed` and exits only then: 3.1 and 4.6 s later on 24 Nov 2026 (0.167.1), and 12 s
/// on a slow link to the provider, against 0.03 s without (issue 757). The Host ends an exec
/// turn at the exit, so the user saw it working that long after its answer, and a queued
/// message waited as long. Nothing else of what the tool does changes.
const QUIET_EXIT: &str = "analytics.enabled=false";
/// What Codex is started without when it is only to read ([`Backend::reads`]).
const NOTHING_TO_ACT_WITH: [&str; 18] = [
    "shell_tool",
    "unified_exec",
    "apps",
    "plugins",
    "hooks",
    "memories",
    "multi_agent",
    "multi_agent_v2",
    "browser_use",
    "computer_use",
    "image_generation",
    "view_image",
    "code_mode_host",
    "remote_plugin",
    "skill_search",
    "shell_snapshot",
    "goals",
    "sleep_tool",
];
/// What of the Host's environment Codex is left with then: where it is, who it runs as,
/// where its login lies, and how it reaches its provider.
const KEPT_APART: [&str; 22] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "CODEX_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_RUNTIME_DIR",
    "OPENAI_API_KEY",
    "DBUS_SESSION_BUS_ADDRESS",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
];

pub struct Codex {
    program: String,
    /// The Codex home and the provider of an agent bound to a provider of its own: every turn
    /// runs with that home and that provider, and on no other ([`crate::own_provider`]).
    own: Option<OwnProvider>,
}

impl Codex {
    pub fn new() -> Self {
        Self::with_program("codex")
    }

    /// Codex under another name or path.
    pub fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            own: None,
        }
    }

    /// Codex for one agent bound to a provider of its own.
    pub fn bound(program: impl Into<String>, own: OwnProvider) -> Self {
        Self {
            program: program.into(),
            own: Some(own),
        }
    }

    /// The home and provider this Codex is bound to, when it is.
    pub fn own(&self) -> Option<&OwnProvider> {
        self.own.as_ref()
    }
}

impl Default for Codex {
    fn default() -> Self {
        Self::new()
    }
}

/// A value for `-c key=value`, which Codex reads as TOML: a JSON string is a TOML string.
fn setting(key: &str, value: &str) -> String {
    format!("{key}={}", Value::String(value.to_string()))
}

impl Backend for Codex {
    fn id(&self) -> &'static str {
        "codex"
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
        // Enforce read-only sandbox on conversation forks (issue 891).
        launch
            .args
            .retain(|arg| arg != "--dangerously-bypass-approvals-and-sandbox");
        if !launch.args.iter().any(|arg| arg == "--sandbox") {
            let insert_at = launch
                .args
                .iter()
                .position(|arg| arg == "exec")
                .map_or(0, |idx| idx + 1);
            launch
                .args
                .splice(insert_at..insert_at, ["--sandbox".to_owned(), "read-only".to_owned()]);
        }
        if first_turn
            && let Some(pos) = launch.args.iter().position(|arg| arg == "resume")
        {
            launch.args[pos] = "fork".to_owned();
        }
    }

    /// A turn of the chat lane takes the user's words while it runs, and says when it took
    /// them; a turn run by itself takes none.
    fn steers(&self) -> crate::Steers {
        crate::Steers::Words
    }

    fn efforts(&self) -> &'static [&'static str] {
        &["low", "medium", "high", "xhigh", "max", "ultra", "persistent"]
    }

    fn launch(&self, spec: &TurnSpec) -> Launch {
        let mut args: Vec<String> = [
            "exec",
            "--json",
            "--dangerously-bypass-approvals-and-sandbox",
            "-c",
            QUIET_EXIT,
        ]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
        let mut env = vec![(SESSION_ENV.to_string(), spec.session.clone())];
        // An agent bound to a provider of its own runs in its own Codex home, and on its
        // provider: set on the command line too, where no profile or project can move it.
        if let Some(own) = &self.own {
            env.push((CODEX_HOME.to_string(), own.home.display().to_string()));
            args.push("-c".to_string());
            args.push(setting("model_provider", &own.provider));
        }
        let given = |value: &Option<String>| value.clone().filter(|value| !value.trim().is_empty());
        if let Some(model) = given(&spec.model) {
            args.push("--model".to_string());
            args.push(model);
        }
        if let Some(effort) = given(&spec.effort) {
            args.push("-c".to_string());
            args.push(setting("model_reasoning_effort", &effort));
        }
        // Who the agent is, as a developer message on top of Codex's own instructions.
        if let Some(identity) = given(&spec.identity) {
            args.push("-c".to_string());
            args.push(setting("developer_instructions", &identity));
        }
        // A thread it has: continue it. Codex names a new one itself.
        if let Some(thread) = given(&spec.backend_session) {
            args.push("resume".to_string());
            args.push(thread);
        }
        // The message is read from standard input: it never has to fit a command line.
        args.push("-".to_string());
        // What the Host says with the prompt comes before it, between the marks the Python
        // Host puts around it for this tool, so that whoever reads Codex's own record of the
        // conversation finds the user's words again (`told::unheaded`).
        let prompt = match &spec.told {
            Some(told) => {
                let head = told.at_head(&spec.session);
                told::headed(&head, None, &spec.prompt)
            }
            None => spec.prompt.clone(),
        };
        Launch {
            prompt_as_file: false,
            before_stop: None,
            program: self.program.clone(),
            args,
            env,
            stdin: prompt.into_bytes(),
        }
    }

    /// Codex's own directory (`CODEX_HOME`, else `.codex` at home; the agent's own home for
    /// one bound to a provider of its own) holds the login it runs with.
    fn login_file(&self, home: &Path) -> Option<PathBuf> {
        if let Some(own) = &self.own {
            return Some(own.home.join("auth.json"));
        }
        let dir = std::env::var_os(CODEX_HOME)
            .filter(|dir| !dir.is_empty())
            .map_or_else(|| home.join(".codex"), PathBuf::from);
        Some(dir.join("auth.json"))
    }

    fn interpreter(&self, turn: u64, name: &str) -> Box<dyn Interpreter> {
        match &self.own {
            Some(own) => Box::new(
                CodexInterpreter::reading(turn, name, Some(own.sessions())).bound_to(own.clone()),
            ),
            None => Box::new(CodexInterpreter::new(turn, name)),
        }
    }

    /// A thread of an agent bound to a provider of its own is kept in its own home: one
    /// that is not there (the home was changed) is begun anew, with the Host's record of the
    /// conversation, and never looked for in another home.
    fn keeps(&self, session: &str) -> bool {
        match &self.own {
            Some(own) => crate::past::codex_rollout(&own.sessions(), session).is_some(),
            None => true,
        }
    }

    /// One `codex exec` that is not kept (`--ephemeral`), may write only where it runs, and
    /// starts where there is no repository too: as the Python Host asks Codex one question
    /// (`backend/codex.py`, `routing_cmd`).
    fn once(&self, question: &Question) -> Option<Launch> {
        let mut args: Vec<String> = [
            "exec",
            "--json",
            "--sandbox",
            "workspace-write",
            "--ephemeral",
            "--skip-git-repo-check",
            "-c",
            QUIET_EXIT,
        ]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
        let given = |value: &Option<String>| value.clone().filter(|value| !value.is_empty());
        if let Some(model) = given(&question.model) {
            args.push("--model".to_string());
            args.push(model);
        }
        if let Some(effort) = given(&question.effort) {
            args.push("-c".to_string());
            args.push(setting("model_reasoning_effort", &effort));
        }
        args.push("-".to_string());
        Some(Launch {
            prompt_as_file: false,
            before_stop: None,
            program: self.program.clone(),
            args,
            env: Vec::new(),
            stdin: question.prompt.clone().into_bytes(),
        })
    }

    /// One `codex exec` that can read and do nothing else: no shell, no tools, no plugins,
    /// no search, none of the user's own settings and rules, a sandbox it may only read in,
    /// and an answer that has to have the shape it is given. As the Python Host starts
    /// Codex to explain the use of tools (`lib/tool_explanations.py`, `_run_codex`).
    fn reads(&self, reading: &Reading) -> Option<Apart> {
        let mut args: Vec<String> = [
            "exec",
            "--ignore-user-config",
            "--ignore-rules",
            "--ephemeral",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "--json",
            "--color",
            "never",
            "--output-schema",
            "{dir}/schema.json",
        ]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
        let given = |value: &Option<String>| value.clone().filter(|value| !value.trim().is_empty());
        if let Some(model) = given(&reading.model) {
            args.push("--model".to_string());
            args.push(model);
        }
        let mut settings = vec![
            setting("approval_policy", "never"),
            setting("web_search", "disabled"),
            "project_doc_max_bytes=0".to_string(),
            "mcp_servers={}".to_string(),
            setting("model_instructions_file", "{dir}/instructions.txt"),
        ];
        if let Some(effort) = given(&reading.effort) {
            settings.push(setting("model_reasoning_effort", &effort));
        }
        for setting in settings {
            args.push("-c".to_string());
            args.push(setting);
        }
        for feature in NOTHING_TO_ACT_WITH {
            args.push("--disable".to_string());
            args.push(feature.to_string());
        }
        for arg in ["--enable", "skip_host_skill_discovery", "-"] {
            args.push(arg.to_string());
        }
        Some(Apart {
            launch: Launch {
                prompt_as_file: false,
                before_stop: None,
                program: self.program.clone(),
                args,
                env: Vec::new(),
                stdin: reading.asked.clone().into_bytes(),
            },
            files: vec![
                ("schema.json".to_string(), reading.schema.clone()),
                ("instructions.txt".to_string(), reading.instructions.clone()),
            ],
            keeps: KEPT_APART.to_vec(),
        })
    }

    /// The last message of the agent among what `codex exec --json` printed.
    fn answered(&self, printed: &str) -> Result<String, String> {
        let events = printed
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok());
        let mut messages = events.filter_map(|event| {
            let item = &event["item"];
            let is_message = event["type"] == "item.completed" && item["type"] == "agent_message";
            let text = item["text"].as_str().filter(|text| !text.trim().is_empty());
            text.filter(|_| is_message).map(str::to_string)
        });
        messages
            .next_back()
            .ok_or_else(|| "codex orchestrator returned no agent message".to_string())
    }
}
