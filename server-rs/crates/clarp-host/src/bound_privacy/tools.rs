use serde_json::Value;

use super::{REFUSED, Reader, Withheld, may_read, refusal_words};
use crate::edge::App;
use crate::fleet::AgentRecord;

// ---- what a bound agent sends ------------------------------------------------------------------

/// What an agent is given of a message a bound agent sends it, where it may not read the
/// sender: that one came, and not what it says. `None` where it may read it.
pub fn withheld_message(sender: &AgentRecord, recipient: &AgentRecord) -> Option<String> {
    if may_read(&Reader::agent(recipient), sender) {
        return None;
    }
    Some(format!(
        "{} sent you a message. Its words are withheld: it is bound to a model provider of \
         its own, and you are not one of the agents its owner lets read it.",
        sender.persona
    ))
}

/// What a team member is given of an update a bound teammate posted, where it may not read
/// that teammate; `None` where it may.
pub fn withheld_update(sender: &AgentRecord, reader: &AgentRecord) -> Option<String> {
    if may_read(&Reader::agent(reader), sender) {
        return None;
    }
    Some("posted an update (words withheld: bound to a model provider of its own)".to_string())
}

/// What a team member is given of an update whose sender, or whose reader, the Host cannot
/// place: it is withheld, since it cannot be said who may read it.
pub const UNPLACED_UPDATE: &str =
    "posted an update (words withheld: its sender could not be placed)";

// ---- the agents' own tools ------------------------------------------------------------------

/// The exit code a tool's read of a withheld agent's words ends with (`EX_NOPERM`).
pub const TOOL_REFUSED: i32 = 77;

/// Whether a verb of an agent's tool reads what one agent wrote: its goals and their
/// documents, the artifacts it published and the cards it asked.
fn reads_about(tool: &str, verb: &str) -> bool {
    match tool {
        "clarp-goal" | "clarp-agent-tasks" => true,
        "clarp-agent-artifacts" => matches!(
            verb,
            "list" | "wait" | "form-events" | "report-history" | "attention"
        ),
        "clarp-story" => matches!(verb, "list" | "delete"),
        _ => false,
    }
}

/// The refusal of a tool's read about a withheld agent: one named by its session or id, by a
/// goal of its, or by an artifact it made. `None` where the call reads no such agent.
pub fn tool_refused(
    app: &App,
    call: &crate::tools::ToolCall,
    withheld: &Withheld,
) -> Option<crate::tools::ToolAnswer> {
    let verb = call.argv.first().map_or("", String::as_str);
    if !reads_about(&call.tool, verb) {
        return None;
    }
    let goals = !matches!(call.tool.as_str(), "clarp-agent-artifacts" | "clarp-story");
    let about = call.argv.iter().find_map(|said| {
        let said = said.trim();
        let said = said.strip_prefix("--session=").unwrap_or(said);
        let maker = (!goals)
            .then(|| crate::library::maker_of(app, said))
            .flatten();
        let owner = goals.then(|| crate::goaltool::owner_of(said).to_string());
        [Some(said.to_string()), maker, owner]
            .into_iter()
            .flatten()
            .find(|agent| withheld.has(agent))
    })?;
    let directory = app.fleet.directory();
    let mut everyone = directory.members.iter().chain(directory.janitors.iter());
    let persona = everyone
        .find(|member| member.record.session == about || member.record.agent_id == about)
        .map_or_else(|| about.clone(), |member| member.record.persona.clone());
    Some(crate::tools::ToolAnswer::said(
        TOOL_REFUSED,
        format!("{}: {REFUSED}: {}", call.tool, refusal_words(&persona)),
    ))
}

/// A tool's answer with every object of a withheld agent in what it printed as JSON blanked.
pub fn tool_blanked(
    mut answer: crate::tools::ToolAnswer,
    withheld: &Withheld,
) -> crate::tools::ToolAnswer {
    let Ok(mut printed) = serde_json::from_str::<Value>(answer.stdout.trim()) else {
        return answer;
    };
    if withheld.walk(&mut printed) {
        let shown = serde_json::to_string_pretty(&printed).unwrap_or_default();
        answer.stdout = format!("{shown}\n");
    }
    answer
}

