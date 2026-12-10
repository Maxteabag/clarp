//! Pure `clarp-admin call` CLI command classification and ring payload building.

use serde_json::{Value, json};

/// Subcommand group for `clarp-admin call <subcommand>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallCliCommand<'a> {
    Status,
    Start,
    End,
    Change(&'a str),
    Ring(&'a str),
}

/// Classifies the first positional subcommand of `clarp-admin call`.
pub fn parse_call_subcommand(command: &str) -> Option<CallCliCommand<'_>> {
    match command {
        "status" => Some(CallCliCommand::Status),
        "start" => Some(CallCliCommand::Start),
        "end" => Some(CallCliCommand::End),
        "add" | "remove" | "hold" | "resume" | "switch" | "transfer" => {
            Some(CallCliCommand::Change(command))
        }
        "ring" | "ring-status" | "ring-cancel" | "rings" => Some(CallCliCommand::Ring(command)),
        _ => None,
    }
}

/// Validates required flags and mutual `--oracle` / `--context-file` constraints for
/// `clarp-admin call ring`.
pub fn validate_ring_cli(
    reason: Option<&str>,
    say: Option<&str>,
    oracle: bool,
    context_file: Option<&str>,
) -> Result<(), String> {
    let mut missing = Vec::new();
    if reason.is_none() {
        missing.push("--reason");
    }
    if say.is_none() {
        missing.push("--say");
    }
    if !missing.is_empty() {
        return Err(format!(
            "the following arguments are required: {}",
            missing.join(", ")
        ));
    }
    let has_context = context_file.is_some_and(|file| !file.is_empty());
    if has_context && !oracle {
        return Err("clarp-admin call ring: --context-file needs --oracle".to_string());
    }
    if oracle && !has_context {
        return Err("clarp-admin call ring: --oracle needs --context-file".to_string());
    }
    Ok(())
}

/// Builds the JSON request body for `clarp-admin call ring`.
pub fn build_ring_request_body(
    reason: Option<&str>,
    say: Option<&str>,
    agent: Option<&str>,
    event_context: Option<Value>,
    listen_first: bool,
) -> Value {
    let mut body = json!({
        "reason": reason,
        "opening_line": say,
    });
    if let Some(agent) = agent.filter(|agent| !agent.is_empty()) {
        body["agent"] = json!(agent);
    }
    if let Some(context) = event_context {
        body["event_context"] = context;
        body["conversation_mode"] = json!("agent_live_v1");
    }
    if listen_first {
        body["opening_mode"] = json!("listen_first");
    }
    body
}
