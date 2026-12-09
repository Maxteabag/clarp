use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::canonical_combining_class;

use super::super::packet::{self, Came, Member};
use super::super::{AGENT_CONTROL, CLARIFY, Decision, JOB, Settings};
use super::{
    CANNOT_COMMAND, FORK_IN_APP, Fixed, NAME_TAKEN, NO_SUCH_AGENT, NO_VOICE_COMMANDS,
    UNSURE_COMMAND, WHICH_AGENT,
};
use crate::janitors::book::{Book as Janitors, World};
use crate::janitors::{demand, option_values};
use crate::python;

pub(super) fn sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The id of the run a message is routed in: made of the id its sender gave it, so that a
/// message that is sent again finds the run it has. A message that came with no id is
/// known by its trace.
pub fn request_id(came: Option<&Came>, trace_id: &str) -> Value {
    let client = match came {
        Some(came) => {
            let id = python::strip(&came.client_id);
            let marked = id.starts_with("u-");
            if marked {
                id.to_string()
            } else {
                format!("u-{id}")
            }
        }
        None => trace_id.to_string(),
    };
    json!(format!("routing-{}", sha256(&client)))
}

/// The agent a session name or an id names.
pub(super) fn lookup<'a>(agents: &'a [Member], key: &str) -> Option<&'a Member> {
    let key = python::strip(key);
    if key.is_empty() {
        return None;
    }
    let by_session = agents.iter().find(|agent| agent.session == key);
    by_session.or_else(|| agents.iter().find(|agent| agent.agent_id == key))
}

/// A spoken name as names are compared: its case folded as Python folds it, and its accents
/// taken off (the signs that combine, after the compatibility decomposition).
pub fn fold(name: &str) -> String {
    let folded = python::casefold(name);
    let bare: String = folded
        .nfkd()
        .filter(|sign| canonical_combining_class(*sign) == 0)
        .collect();
    python::strip(&bare).to_string()
}

/// The agents a spoken name stands for: the agent of that session or id where there is
/// one, else every agent whose session or name it is, case and accents aside. Agents that
/// were put away and janitors count, so that one out of reach is told apart from one that
/// does not exist.
pub(super) fn agents_named<'a>(agents: &'a [Member], name: &str) -> Vec<&'a Member> {
    if let Some(exact) = lookup(agents, name) {
        return vec![exact];
    }
    let key = fold(name);
    if key.is_empty() {
        return Vec::new();
    }
    let named = |agent: &&Member| fold(&agent.session) == key || fold(&agent.persona) == key;
    agents.iter().filter(named).collect()
}

/// A status kept in a receipt, where a reply to a client can carry it: a whole number from 200 to
/// 599 but 204 and 304 (yes and no are none). A client cannot read the others as this answer: 0 or
/// 99 make the status line unreadable, one of the hundreds is passed over as interim, and the
/// hundreds, 204 and 304 carry no body, so the answer would be lost.
pub(super) fn answerable(status: &Value) -> Option<u16> {
    // A fraction is no whole number, though it be 200.0.
    let status = status.as_i64()?;
    let status = u16::try_from(status).ok()?;
    ((200..=599).contains(&status) && ![204, 304].contains(&status)).then_some(status)
}

/// One receipt with the fields of another added.
pub(super) fn merged(receipt: &Value, more: &Value) -> Value {
    let mut merged = receipt.clone();
    if let (Some(into), Some(more)) = (merged.as_object_mut(), more.as_object()) {
        into.extend(more.iter().map(|(key, value)| (key.clone(), value.clone())));
    }
    merged
}

/// What a run is closed with where its receipt was refused: what its first answer said (its
/// status and tool, and its session where that fits) beside its action, recipient and status of
/// failure; without the session where that does not fit; else its action alone.
pub(super) fn least_receipt(receipt: &Value, action: &str) -> Value {
    const KEPT: [&str; 9] = [
        "status",
        "target_agent_id",
        "http_status",
        "answer_status",
        "answer_dispatch",
        "answer_session",
        "decision_id",
        "decision_target",
        "decision_action",
    ];
    let kept = KEPT.iter().filter_map(|key| {
        let value = receipt.get(*key)?;
        Some(((*key).to_string(), value.clone()))
    });
    let mut least = Value::Object(kept.collect());
    if !demand::fits(&least)
        && let Some(least) = least.as_object_mut()
    {
        least.remove("answer_session");
    }
    if !demand::fits(&least) {
        least = json!({ "status": action });
    }
    least
}

/// The session a name stands for: its one agent, by id, session or voice name (one that was put
/// away and a janitor too); `""` for none, or for more than one.
pub(super) fn resolved(agents: &[Member], name: &str) -> String {
    let name = python::strip(name);
    match agents_named(agents, name).as_slice() {
        [one] if !name.is_empty() => one.session.clone(),
        _ => String::new(),
    }
}

/// The names a command gives: the decision's own and, of a command for an agent, the payload's.
pub(super) fn names_given(decision: &Decision) -> Vec<&str> {
    let mut names = vec![python::strip(&decision.target_session)];
    if decision.kind == AGENT_CONTROL {
        let payload = decision.control_payload.as_ref();
        let given = payload.and_then(|payload| payload.get("name"));
        names.push(given.and_then(Value::as_str).map_or("", python::strip));
    }
    names.retain(|name| !name.is_empty());
    names
}

/// The session every name a command gives resolves to, one agent; `""` for none, for more than
/// one, for names that disagree, or where it gives no name.
pub(super) fn named_session(decision: &Decision, agents: &[Member]) -> String {
    let mut sessions: Vec<String> = Vec::new();
    for name in names_given(decision) {
        let session = resolved(agents, name);
        if !sessions.contains(&session) {
            sessions.push(session);
        }
    }
    match sessions.as_slice() {
        [one] => one.clone(),
        _ => String::new(),
    }
}

/// Whether a command is carried out: the sentence it is refused with, where it is, and the
/// session its name resolved to (`""` where it resolved to none, and for a command that makes an
/// agent). A refused command still names the session its name resolved to: one out of reach. A
/// name given anywhere, the decision's own or, of a command for an agent, the payload's, is the
/// target; the agent the message was said to is the target only where none is given. It acts only
/// on an agent of the packet: in a call, one of the call. `asked`: the command, as it is compared.
pub(super) fn command_check(
    decision: &Decision,
    asked: &str,
    sure: bool,
    shown: &[&str],
    requested: &str,
    agents: &[Member],
) -> (Option<Fixed>, String) {
    if !sure {
        return (Some(UNSURE_COMMAND), named_session(decision, agents));
    }
    let of_agents = decision.kind == AGENT_CONTROL;
    if of_agents && asked == "fork" {
        // No source of a fork is taken from the router; a real agent it names is kept.
        return (Some(FORK_IN_APP), named_session(decision, agents));
    }
    if of_agents && asked == "create" {
        // A name the voice already gives an agent (one that was put away too) is taken: the
        // Host compares names as they are written only. (A blank name names nobody.)
        let payload = decision.control_payload.as_ref();
        let given = payload.and_then(|payload| payload.get("name"));
        let given = given.and_then(Value::as_str).unwrap_or_default();
        if !agents_named(agents, given).is_empty() {
            return (Some(NAME_TAKEN), String::new());
        }
        return (None, String::new());
    }
    let names = names_given(decision);
    let agent = if names.is_empty() {
        lookup(agents, requested)
    } else {
        let mut found: Vec<&Member> = Vec::new();
        for name in names {
            match agents_named(agents, name).as_slice() {
                [] => return (Some(NO_SUCH_AGENT), String::new()),
                [one] => found.push(one),
                _ => return (Some(WHICH_AGENT), String::new()),
            }
        }
        // The two names given disagree.
        if found
            .iter()
            .any(|agent| agent.agent_id != found[0].agent_id)
        {
            return (Some(WHICH_AGENT), String::new());
        }
        found.first().copied()
    };
    let Some(agent) = agent else {
        return (Some(NO_SUCH_AGENT), String::new());
    };
    if !agent.voice_target {
        return (Some(NO_VOICE_COMMANDS), agent.session.clone());
    }
    // No packet shows an agent that was put away: it is out of reach as one of another call is.
    if !shown.contains(&agent.session.as_str()) {
        return (Some(CANNOT_COMMAND), agent.session.clone());
    }
    (None, agent.session.clone())
}

/// The name of the agent of a session, or the session's own name where it has none.
pub(super) fn name_of(agents: &[Member], session: &str) -> String {
    let persona = lookup(agents, session).map(|agent| agent.persona.as_str());
    persona
        .filter(|persona| !persona.is_empty())
        .unwrap_or(session)
        .to_string()
}

/// The session a decision names, where it is one of those the model was shown and its
/// agent can be spoken to.
pub(super) fn valid<'a>(agents: &[Member], shown: &[&str], session: &'a str) -> Option<&'a str> {
    let agent = lookup(agents, session).filter(|_| shown.contains(&session));
    agent
        .filter(|agent| !agent.archived && agent.voice_target)
        .map(|_| session)
}

/// How the router is set, read from what a janitor keeps of its job.
pub(super) fn settings_of(
    options: Option<&Value>,
    enabled: bool,
    provider: &str,
    model: &str,
    effort: &str,
) -> Settings {
    let options = option_values(JOB, options).unwrap_or_default();
    let unset = Settings::default();
    let yes = |key: &str, or: bool| options.get(key).and_then(Value::as_bool).unwrap_or(or);
    let voice = options.get("voice_id").and_then(Value::as_str);
    let bar = options.get("confidence_threshold").and_then(Value::as_f64);
    let time = options.get("timeout_ms").and_then(Value::as_i64);
    Settings {
        enabled,
        hands_free_only: yes("hands_free_only", unset.hands_free_only),
        fallback_only: yes("fallback_only", unset.fallback_only),
        confidence_threshold: bar.unwrap_or(unset.confidence_threshold),
        provider: provider.to_string(),
        model: model.to_string(),
        effort: effort.to_string(),
        timeout_ms: time.unwrap_or(unset.timeout_ms),
        voice_id: voice.map_or(unset.voice_id, str::to_string),
    }
}

/// How the router of a Host is set: as the janitor of the Host's own keeps it whose job
/// routing is. `None`: the Host has no such janitor.
pub fn settings(janitors: &Janitors, world: &dyn World) -> Option<Settings> {
    let own = janitors
        .builtins
        .iter()
        .find(|(_, role)| role.as_str() == JOB);
    let (id, _) = own?;
    let config = janitors.configs.get(id)?;
    let agent = world.agent(id)?;
    let provider = config.execution.get("provider").and_then(Value::as_str);
    let options = Value::Object(config.options.clone());
    Some(settings_of(
        Some(&options),
        config.enabled,
        provider.unwrap_or_default(),
        &agent.model,
        &agent.effort,
    ))
}

/// A decision turned into a question to the user: in the model's own words where it gave
/// some, else in these.
pub(super) fn as_question(mut decision: Decision, words: &str) -> Decision {
    decision.kind = CLARIFY.to_string();
    if decision.spoken_text.is_empty() {
        decision.spoken_text = words.to_string();
    }
    if decision.phrase_key.is_empty() {
        decision.phrase_key = "clarify_target".to_string();
    }
    decision
}

/// How an agent is doing, in one sentence: by what it last said, else by what it was last
/// doing.
pub(super) fn status_of(agent: &Member) -> String {
    let persona = &agent.persona;
    let said = packet::last_said(agent, "assistant", 2);
    let last = said.last().and_then(|said| said["text"].as_str());
    match (last, &agent.state) {
        (Some(text), _) => format!(
            "{persona} was last working on: {}",
            python::first(text, 180)
        ),
        (None, Some(state)) => format!("{persona} is currently {}.", state.kind),
        (None, None) => format!("{persona} is active, but I do not have recent work details yet."),
    }
}

