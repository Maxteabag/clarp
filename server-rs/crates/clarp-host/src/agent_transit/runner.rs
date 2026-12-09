use std::sync::Arc;
use std::time::Duration;

use clarp_actor::TRANSIT_ROW;
use clarp_backend::transit;
use serde_json::json;

use crate::edge::App;
use crate::fleet::{AgentRecord, Amend};
use crate::roster::Fields;

use super::{Change, Changed, Progress, Refused, budget_of, reach};

pub(super) struct Shown {
    pub(super) backend: String,
    pub(super) model: String,
    pub(super) old_backend: String,
    pub(super) old_model: String,
}

pub(super) struct Goal {
    pub(super) id: String,
    pub(super) backend: String,
    pub(super) model: String,
    pub(super) effort: String,
    pub(super) preserve_selection: bool,
    pub(super) tool_version: Option<String>,
    pub(super) shown: Shown,
}

/// A change failed, and nothing changed: the row every app shows, and the event.
/// What the row every app shows says of why a change failed: a person's words, not the
/// tool's. What the tool said stays in the event's `error` and the Host's log.
pub(super) fn plain_reason(stage: &str, backend: &str, shown: &str) -> String {
    match stage {
        "translating" | "translate" | "registering" | "register" if backend == "opencode" => {
            "the conversation couldn't be imported into OpenCode".to_string()
        }
        "translating" | "translate" | "registering" | "register" => {
            format!("the conversation couldn't be written for {shown}")
        }
        "turn_running" => "a turn started".to_string(),
        "messages_waiting" => "messages are waiting".to_string(),
        "switching" => "the agent couldn't be switched".to_string(),
        _ => "something went wrong".to_string(),
    }
}

pub(super) async fn fail(app: &App, member: &crate::fleet::Member, goal: &Goal, stage: &str, why: String) {
    eprintln!(
        "clarp-host: moving agent {} to {} failed at {stage}: {why}",
        member.record.session, goal.backend
    );
    let reason = plain_reason(stage, &goal.backend, &goal.shown.backend);
    let row = format!(
        "Couldn't move to {}: {reason}. Still on {} · {}.",
        goal.shown.backend, goal.shown.old_backend, goal.shown.old_model
    );
    let at = app.clock.now_ms();
    let _ = member.agent.note(format!("{TRANSIT_ROW}{at}"), row).await;
    reach(
        &app.hub,
        app.clock.now_ms(),
        &goal.id,
        "failed",
        &[("error", json!(why))],
    );
}

/// Carries out a change that began: to `done`, or to `failed` with nothing changed.
pub(super) async fn run(app: &App, member: &crate::fleet::Member, before: &AgentRecord, goal: Goal) {
    // The same tool: only the model or the effort changes.
    if goal.backend == before.backend {
        let mut tune = Fields::new();
        tune.insert("session".into(), json!(before.agent_id));
        tune.insert("model".into(), json!(goal.model));
        tune.insert("effort".into(), json!(goal.effort));
        match crate::roster::tune(app, &tune).await {
            Ok(_) => {
                let at = app.clock.now_ms();
                let row = format!("Now on {}.", goal.shown.model);
                let _ = member.agent.note(format!("{TRANSIT_ROW}{at}"), row).await;
                reach(&app.hub, app.clock.now_ms(), &goal.id, "done", &[]);
            }
            Err(refusal) => fail(app, member, &goal, "switching", refusal.answered().1).await,
        }
        return;
    }
    let result = carry_at_boundary(app, member, before, &goal).await;
    // The successful change reopens the agent on the new backend before it takes this ask.
    // On failure it releases the same mailbox to the unchanged backend.
    let released = member.agent.hold_for_transit(false).await;
    let carried = match result {
        Ok(carried) => carried,
        Err((stage, why)) => return fail(app, member, &goal, stage, why).await,
    };
    let counts = json!({
        "turns": carried.carried,
        "user": carried.user,
        "assistant": carried.assistant,
        "omitted": carried.omitted,
        "summary": carried.summary,
    });
    if let Err(why) = released {
        eprintln!(
            "clarp-host: {} could not release the Transit hold: {}",
            before.session, why.0
        );
    }
    reach(
        &app.hub,
        app.clock.now_ms(),
        &goal.id,
        "done",
        &[("carried", counts)],
    );
}

async fn carry_at_boundary(
    app: &App,
    member: &crate::fleet::Member,
    before: &AgentRecord,
    goal: &Goal,
) -> Result<Changed, (&'static str, String)> {
    member
        .agent
        .await_transit_boundary()
        .await
        .map_err(|why| ("reading", why.0))?;
    let progress = {
        let (hub, clock, id) = (app.hub.clone(), app.clock.clone(), goal.id.clone());
        Progress(Arc::new(move |phase| {
            reach(&hub, clock.now_ms(), &id, phase, &[])
        }))
    };
    let budget = budget_of(&goal.backend, &goal.model);
    // A tool of the same store goes on in the same conversation: there is nothing to summarize.
    let same_store = clarp_backend::same_store(&before.backend, &goal.backend);
    let summary = if same_store {
        None
    } else {
        summarized(app, member, budget).await
    };
    let change = Change {
        from: before.backend.clone(),
        backend: goal.backend.clone(),
        model: goal.model.clone(),
        effort: goal.effort.clone(),
        preserve_selection: goal.preserve_selection,
        tool_version: goal.tool_version.clone(),
        shown_as: (goal.shown.backend.clone(), goal.shown.model.clone()),
        shown_from: goal.shown.old_backend.clone(),
        budget,
        summary,
        same_store,
        progress,
    };
    let carried = match member.agent.change_tool(change).await {
        Ok(Ok(changed)) => changed,
        Ok(Err(Refused::Busy { live, .. })) => {
            let why = if live {
                "a turn started"
            } else {
                "messages are waiting"
            };
            let stage = if live {
                "turn_running"
            } else {
                "messages_waiting"
            };
            return Err((stage, why.to_string()));
        }
        Ok(Err(Refused::Failed { stage, why })) => {
            return Err((stage, why));
        }
        Err(unavailable) => return Err(("reading", unavailable.0)),
    };
    // The log has the change: the fleet's record follows it. Should that fail, the agent runs
    // on the new tool all the same, and its record is put right when the Host next opens it.
    let amend = if goal.preserve_selection {
        Amend::RetiredAgy
    } else {
        Amend::ToolChanged {
            backend: goal.backend.clone(),
            model: goal.model.clone(),
            effort: goal.effort.clone(),
        }
    };
    let kept = app
        .fleet
        .amend_any(before.agent_id.clone(), amend)
        .await
        .map_err(|why| why.0)
        .and_then(|record| record.map_err(|why| format!("{why:?}")));
    if let Err(why) = kept {
        app.fleet.unkept("agent-transit", &why);
    }
    Ok(carried)
}

/// The context window Codex's configuration sets (`model_context_window`, in the active
/// profile or at the top), which Codex itself holds its model to: for `model` where that is
/// the model the configuration runs, or the tool's default (`""`). Another model is held to
/// what the Host knows of it.
pub(super) fn codex_window(config: &toml::Table, model: &str) -> Option<usize> {
    let profile = crate::owner::text_at(config, &["profile"]);
    let in_profile = |key: &str| {
        let profile = profile.as_deref()?;
        config
            .get("profiles")?
            .as_table()?
            .get(profile)?
            .as_table()?
            .get(key)
            .cloned()
    };
    let runs = profile
        .as_deref()
        .and_then(|profile| crate::owner::text_at(config, &["profiles", profile, "model"]))
        .or_else(|| crate::owner::text_at(config, &["model"]));
    if !model.is_empty() && runs.as_deref() != Some(model) {
        return None;
    }
    let window = in_profile("model_context_window")
        .or_else(|| config.get("model_context_window").cloned())?
        .as_integer()?;
    usize::try_from(window).ok().filter(|window| *window > 0)
}

// ---- what stands for what does not fit ------------------------------------------------------

/// How long another model is given to summarize older conversation.
const MODEL_WITHIN: Duration = Duration::from_secs(180);
/// How much of the older part of the conversation another model is given to summarize.
const MODEL_READS: usize = 300_000;
/// Summary calls run outside the mailbox so they cannot delay its first turn by joining it.
const SUMMARIZERS: [(&str, &str); 2] = [("codex", ""), ("claude", "haiku")];

async fn summarized(
    app: &App,
    member: &crate::fleet::Member,
    budget: usize,
) -> Option<transit::Summary> {
    let said = member.agent.said_so_far(budget).await.ok()?;
    let fitted = transit::fitted(&said, budget, None, "", "");
    if fitted.from == 0 {
        return None;
    }
    by_a_model(app, &said[..fitted.from]).await
}

/// A summary by a cheap model, of the older part of the conversation as the Host recorded it.
async fn by_a_model(app: &App, older: &[transit::Said]) -> Option<transit::Summary> {
    let (instructions, asked, schema) = transit::summary_reading(older, MODEL_READS);
    for (backend, model) in SUMMARIZERS {
        let reading = clarp_backend::Reading {
            instructions: instructions.clone(),
            asked: asked.clone(),
            schema: schema.clone(),
            model: (!model.is_empty()).then(|| model.to_string()),
            effort: None,
        };
        match crate::once::read_on(app, backend, &reading, MODEL_WITHIN).await {
            Ok(answer) => {
                let text = clarp_kernel::router::extract_json(&answer)
                    .ok()
                    .and_then(|object| object.get("summary")?.as_str().map(str::to_string))
                    .filter(|text| !text.trim().is_empty());
                if let Some(text) = text {
                    let tool = clarp_backend::catalogue::declared(backend)["shown"]["label"]
                        .as_str()
                        .unwrap_or(backend)
                        .to_string();
                    let by = if model.is_empty() {
                        tool
                    } else {
                        format!("{tool} ({model})")
                    };
                    return Some(transit::Summary {
                        text,
                        by: transit::SummaryBy::Model(by),
                    });
                }
                eprintln!("clarp-host: {backend} gave no summary of a moving conversation");
            }
            Err(why) => eprintln!(
                "clarp-host: {backend} could not summarize a moving conversation: {}",
                why.words()
            ),
        }
    }
    None
}

/// Formats a `transit::Summary` into clean markdown prose for session compaction handoffs.
pub(crate) fn format_summary_markdown(summary: &transit::Summary) -> String {
    let body: String = summary
        .text
        .trim()
        .chars()
        .take(transit::SUMMARY_MOST)
        .collect();
    body
}

/// Summarizes a conversation transcript with the Host's configured summarizer model, returning
/// clean markdown prose when a summarizer succeeded (or `None` when none is available).
pub(crate) async fn summarize_for_session_compaction(
    app: &App,
    said: &[transit::Said],
) -> Option<String> {
    if said.is_empty() {
        return None;
    }
    let summary = by_a_model(app, said).await?;
    let markdown = format_summary_markdown(&summary);
    (!markdown.trim().is_empty()).then_some(markdown)
}

