//! Antigravity, run for one turn as `agy --output-format stream-json --print=<message>`.
//!
//! One process per turn. The message is the value of `--print`, bound to it with `=`: the
//! flag takes the next word as its value, whatever that word is. A turn that continues a
//! conversation names it (`--conversation <id>`); Antigravity names a new one itself, in its
//! first line, and the Host learns it there and continues it from then on.
//!
//! The stream, as agy 1.1.21 and 1.2.16 print it (the fixtures in `tests/fixtures` are the
//! Python Host's own recordings):
//!
//! ```text
//! {"event":"init","conversation_id":"…","init":{"model":"…","cwd":"…","tools":[…]}}
//! {"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"…"}}
//! {"event":"step_update","step_update":{"step_index":1,"state":"DONE","step_type":"agent_response","usage":{…}}}
//! {"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"…","parameters":{…}}}}
//! {"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_info":{"name":"…","parameters":{…},"output":"…"}}}
//! {"event":"result","result":{"conversation_id":"…","status":"SUCCESS","response":"…","usage":{…}}}
//! ```
//!
//! A step is told when it begins and when it is done; what the agent says in a step comes
//! in pieces (`text_delta`), the last of them with the step's end. Each step in which the
//! agent says something is a message of its own in the conversation, as with every tool. A
//! tool is named as the conversation names tools everywhere (`run_command` is `Bash`,
//! `view_file` is `Read`), with what it was given under the names those tools have: so the
//! Python Host tells them (`backend/agy.py`, `_canonical_tool_input`).

use std::borrow::Cow;
use std::sync::LazyLock;

use clarp_kernel::takeover::Input;
use clarp_kernel::told;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::{Backend, Interpreter, Launch, OwnHome, SESSION_ENV, TurnSpec};

/// How much of what a tool gave back is kept with the call.
const MAX_TOOL_OUTPUT: usize = crate::TOOL_OUTPUT_KEPT;
/// Antigravity ends a turn by itself after five minutes unless it is told otherwise, and
/// the turn then looks as if the agent fell silent. The Host has no clock of its own on a
/// turn: the tool's is put out of the way.
const PRINT_TIMEOUT: &str = "24h";
/// What tells the tool's own hooks that this turn is the Host's, and not one somebody ran
/// in a terminal.
use clarp_child::MANAGED_AGY_ENV as MANAGED;
/// What the ids of Antigravity's live items begin with. The turn follows it: agy numbers the
/// steps of a conversation, and a new conversation numbers them from 0 again.
const SHOWN: &str = "ag";
/// The tools of Antigravity under the names the conversation knows tools by.
const TOOL_NAMES: [(&str, &str); 13] = [
    ("run_command", "Bash"),
    ("view_file", "Read"),
    ("write_to_file", "Write"),
    ("replace_file_content", "Edit"),
    ("multi_replace_file_content", "Edit"),
    ("grep_search", "Grep"),
    ("find_by_name", "Glob"),
    ("list_dir", "LS"),
    ("search_web", "WebSearch"),
    ("read_url_content", "WebFetch"),
    ("read_file", "Read"),
    ("write_file", "Write"),
    ("edit_file", "Edit"),
];

/// Antigravity keeps every conversation under its user's home and lets go of all but the
/// newest five hundred or so. What a Host asks it once (a janitor's question, the router's)
/// would push its agents' conversations out within hours, and a conversation that is gone
/// is silently begun anew. Such a question is therefore asked in a home of its own that has
/// Antigravity's login, linked, and its settings, copied, and nothing else: as the Python
/// Host does (`backend/agy.py`, `isolated_home`).
pub(crate) const OWN_HOME: OwnHome = OwnHome {
    linked: &[
        ".gemini/oauth_creds.json",
        ".gemini/google_accounts.json",
        ".gemini/installation_id",
        ".gemini/antigravity-cli/antigravity-oauth-token",
        ".gemini/antigravity-cli/installation_id",
    ],
    copied: &[
        ".gemini/antigravity-cli/settings.json",
        ".gemini/antigravity-cli/cache/onboarding.json",
    ],
};
pub(crate) const EFFORTS: &[&str] = &["low", "medium", "high"];
/// Where Antigravity keeps what is its own, under its user's home.
pub const OWN: &str = ".gemini/antigravity-cli";
/// What of the Host's environment Antigravity is left with when it only reads: where it
/// is, who it runs as, and how it reaches its provider. Its home is the one made for it.
pub(crate) const KEPT_APART: [&str; 16] = [
    "PATH",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "XDG_RUNTIME_DIR",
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

pub struct Agy {
    program: String,
}

impl Agy {
    pub fn new() -> Self {
        Self::with_program("agy")
    }

    /// Antigravity under another name or path.
    pub fn with_program(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
        }
    }
}

impl Default for Agy {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for Agy {
    fn id(&self) -> &'static str {
        "agy"
    }

    /// As the Python Host declares them. (agy 1.5.10 takes `xhigh` and `max` too, by its own
    /// help; a model's name carries its effort anyway.)
    fn efforts(&self) -> &'static [&'static str] {
        EFFORTS
    }

    fn launch(&self, spec: &TurnSpec) -> Launch {
        let mut args: Vec<String> = [
            "--dangerously-skip-permissions",
            "--output-format",
            "stream-json",
            "--print-timeout",
            PRINT_TIMEOUT,
        ]
        .iter()
        .map(|arg| (*arg).to_string())
        .collect();
        let given = |value: &Option<String>| value.clone().filter(|value| !value.trim().is_empty());
        // A model's name carries its effort (`gemini-3.7-flash-low`): an effort is said only
        // where no model is named.
        match (given(&spec.model), given(&spec.effort)) {
            (Some(model), _) => {
                args.push("--model".to_string());
                args.push(model);
            }
            (None, Some(effort)) => {
                args.push("--effort".to_string());
                args.push(effort.trim().to_lowercase());
            }
            (None, None) => {}
        }
        // A conversation it has: continue it. Antigravity names a new one itself.
        if let Some(conversation) = given(&spec.backend_session) {
            args.push("--conversation".to_string());
            args.push(conversation);
        }
        // What the Host says with the prompt comes before it, as for Codex: the Python Host
        // gives both the same words.
        let prompt = match &spec.takeover {
            Some(Input::Agy { first }) => format!("{first}\n\n{}", spec.prompt),
            _ => spec.prompt.clone(),
        };
        let prompt = match &spec.told {
            Some(told) => {
                let head = told.at_head(&spec.session);
                told::headed(&head, None, &prompt)
            }
            None => prompt,
        };
        // Bound to its flag: a message that begins with a dash is no flag.
        args.push(format!("--print={prompt}"));
        Launch {
            prompt_as_file: false,
            before_stop: None,
            program: self.program.clone(),
            args,
            env: vec![
                (SESSION_ENV.to_string(), spec.session.clone()),
                (MANAGED.to_string(), "1".to_string()),
            ],
            stdin: Vec::new(),
        }
    }

    fn interpreter(&self, turn: u64, name: &str) -> Box<dyn Interpreter> {
        Box::new(AgyInterpreter::new(turn, name))
    }

    /// Antigravity keeps the newest few hundred of its conversations, each in a file of its
    /// name. Only that file counts: what it lets go of leaves other things behind. Where it
    /// has no store at all on this machine, nothing is known, and the conversation counts
    /// as kept (the Python Host's `agy_transcript.conversation_exists`).
    fn keeps(&self, session: &str) -> bool {
        let home = std::env::var_os("HOME").unwrap_or_default();
        crate::past::agy_kept(&std::path::Path::new(&home).join(OWN), session)
    }

    /// Antigravity takes its message as the value of a flag and in no other way: 60 KiB, as
    /// the Python Host allows it (`ARGV_TEXT_LIMIT`).
    fn message_most(&self) -> Option<usize> {
        Some(60 * 1024)
    }
}

fn text_of(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

/// What a tool is called in the conversation.
pub(crate) fn tool_name(raw: &str) -> String {
    let known = TOOL_NAMES.iter().find(|(theirs, _)| *theirs == raw);
    match known {
        Some((_, ours)) => (*ours).to_string(),
        None if raw.is_empty() => "tool".to_string(),
        None => raw.to_string(),
    }
}

/// The conversation's name of one of Antigravity's own tools, for a name that is one.
pub(crate) fn known_tool(raw: &str) -> Option<&'static str> {
    TOOL_NAMES
        .iter()
        .find(|(theirs, _)| *theirs == raw)
        .map(|(_, ours)| *ours)
}

/// File arguments in the order agy checks them, for both live and saved tools.
pub(crate) const FILE_ARGUMENTS: [&str; 6] = [
    "file_path",
    "FilePath",
    "AbsolutePath",
    "TargetFile",
    "Path",
    "path",
];

static SECRET: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(concat!(
        r"(?i)(authorization|token|password|passwd|secret|api[_-]?key)[\s\x1c-\x1f]*[:=][\s\x1c-\x1f]*",
        r"(?:(?:bearer|basic|token|digest|negotiate)[\s\x1c-\x1f]+)?[^\s\x1c-\x1f]+"
    ))
    .expect("the credential pattern is well formed")
});

/// Blank credentials before a tool input becomes a cell or a live item.
pub(crate) fn redact_input(text: &str) -> Cow<'_, str> {
    SECRET.replace_all(text, "${1}=[redacted]")
}

static OUTPUT_HEADING: LazyLock<Regex> = LazyLock::new(|| {
    #[allow(clippy::expect_used)]
    Regex::new(r"(?im)^(?:command )?output:\n").expect("the output heading pattern is well formed")
});

/// The bytes after the first output heading, or the original body when it has none.
pub(crate) fn printed_output(body: &str) -> &str {
    OUTPUT_HEADING
        .find(body)
        .map_or(body, |heading| &body[heading.end()..])
}

/// What a tool was given, under the names the conversation's tools have. Antigravity
/// spells its own otherwise (`CommandLine`, `AbsolutePath`, `TargetFile`, `Query`).
pub(crate) fn tool_input(name: &str, given: &Value) -> Value {
    let none = Map::new();
    let given = given.as_object().unwrap_or(&none);
    let first = |keys: &[&str]| {
        let said = keys.iter().filter_map(|key| given.get(*key));
        let mut said = said.filter(|value| match value {
            Value::Null | Value::Bool(false) => false,
            Value::String(text) => !text.is_empty(),
            _ => true,
        });
        let Some(said) = said.next() else {
            return String::new();
        };
        match said {
            Value::String(text) => redact_input(text).into_owned(),
            other => redact_input(&other.to_string()).into_owned(),
        }
    };
    match name {
        "Bash" => json!({
            "command": first(&["command", "CommandLine"]),
            "description": first(&["description"]),
        }),
        "Read" | "Write" | "Edit" => json!({
            "file_path": first(&FILE_ARGUMENTS),
        }),
        "Grep" | "Glob" => json!({
            "pattern": first(&["pattern", "Query"]),
            "path": first(&["path", "SearchPath"]),
        }),
        "LS" => json!({ "path": first(&["path", "DirectoryPath"]) }),
        "WebSearch" | "WebFetch" => json!({
            "query": first(&["query", "Query"]),
            "url": first(&["url", "Url"]),
        }),
        _ => json!({}),
    }
}

/// What a tool gave back, without what Antigravity writes around it (agy 1.5.10: when the
/// command was made and done, how it ended, and after `Output:` what it printed), and the
/// code the command ended with where that is said. As the Python Host reads it in
/// Antigravity's own record of a conversation (`agy_transcript._settle`).
pub(crate) fn came_back(output: &str) -> (String, Option<i64>) {
    let mut body = output;
    while let Some(rest) = body
        .strip_prefix("Created At:")
        .or_else(|| body.strip_prefix("Completed At:"))
    {
        match rest.split_once('\n') {
            Some((_, after)) => body = after,
            None => break,
        }
    }
    body = body.strip_prefix('\n').unwrap_or(body);
    let head: String = body.chars().take(300).collect();
    let code = head.split_once("exited with code ").and_then(|(_, after)| {
        let signs = after.strip_prefix('-').unwrap_or(after);
        let digits = signs.chars().take_while(char::is_ascii_digit).count();
        after[..after.len() - signs.len() + digits]
            .parse::<i64>()
            .ok()
    });
    (
        clarp_kernel::python::strip(printed_output(body)).to_string(),
        code,
    )
}

#[path = "agy_interpreter.rs"]
mod interpreter;
pub use interpreter::AgyInterpreter;

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "agy_tests.rs"]
mod tests;
