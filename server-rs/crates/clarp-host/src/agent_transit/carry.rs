use clarp_actor::{Actor, ActorError, Outputs};
use clarp_backend::transit::{self, CARRIED_MOST, Place};

use crate::fleet::AgentRecord;

use super::runner::codex_window;
use super::{Change, Changed, Refused};

/// The row every app shows when the change is done.
pub(super) fn done_row(backend: &str, model: &str, omitted: usize, summarized: bool) -> String {
    let turns = match omitted {
        1 => "its oldest turn".to_string(),
        _ => format!("its oldest {omitted} turns"),
    };
    match (omitted, summarized) {
        (0, _) => format!("Now on {backend} · {model}. The conversation came along."),
        (_, true) => format!(
            "Now on {backend} · {model}. The conversation came along, {turns} as a summary."
        ),
        (_, false) => {
            format!("Now on {backend} · {model}. The conversation came along, except {turns}.")
        }
    }
}

/// How many signs of the conversation `backend` is given at most on `model`: about 60% of
/// what the model takes in ([`transit::budget`]), or of what Codex's own configuration says
/// its model takes in ([`codex_window`]); for a tool whose first turn opens with the record
/// on its command line, as much as fits there ([`clarp_kernel::told::CARRIED_MOST`]).
pub fn budget_of(backend: &str, model: &str) -> usize {
    let configured = (backend == "codex")
        .then(|| {
            let file = crate::past::codex_home(&crate::config::home()).join("config.toml");
            let config: toml::Table = std::fs::read_to_string(file).ok()?.parse().ok()?;
            codex_window(&config, model)
        })
        .flatten();
    let budget = configured.map_or_else(
        || transit::budget(backend, model),
        transit::budget_of_tokens,
    );
    let on_its_command_line = transit::writer(backend).is_none()
        && clarp_backend::by_id(backend).is_some_and(|tool| tool.message_most().is_some());
    if on_its_command_line {
        budget.min(clarp_kernel::told::CARRIED_MOST)
    } else {
        budget
    }
}

/// Carries the agent's conversation into `change.backend` and records, in the agent's log,
/// that it goes on with it, with the row every app shows of it. Run on the agent's own
/// thread, so nothing can start a turn in between. `record` is the agent as the fleet has it.
pub(crate) fn carry(
    actor: &mut Actor,
    record: &AgentRecord,
    change: &Change,
    now_ms: i64,
) -> Result<(Result<Changed, Refused>, Outputs), ActorError> {
    carry_with(actor, record, change, now_ms, None, transit::validate)
}

pub(super) fn carry_with(
    actor: &mut Actor,
    record: &AgentRecord,
    change: &Change,
    now_ms: i64,
    tool_home_override: Option<std::path::PathBuf>,
    validate: impl FnOnce(&str, &transit::Written) -> Result<(), transit::Failed>,
) -> Result<(Result<Changed, Refused>, Outputs), ActorError> {
    if let Some((live, waiting)) = actor.busy_for_change() {
        return Ok((Err(Refused::Busy { live, waiting }), Outputs::default()));
    }
    if change.same_store {
        return in_the_same_store(actor, change, now_ms);
    }
    let mut said = actor.said_so_far(CARRIED_MOST.min(change.budget))?;
    // Claude keeps whole the results the Host kept only the start of.
    if record.backend == "claude" {
        let projects = transit::tool_home("claude", &crate::config::home()).join("projects");
        transit::whole_results(&mut said, &projects, &record.cwd);
    }
    let fitted = transit::fitted(
        &said,
        change.budget,
        change.summary.as_ref(),
        &change.shown_from,
        &change.shown_as.0,
    );
    let from = fitted.from;
    let kept = &said[from..];
    let carried = transit::with_head(&said, &fitted);
    change.progress.tell("translating");
    let written = match transit::writer(&change.backend) {
        Some(writer) if !kept.is_empty() => {
            let place = Place {
                // An OpenCode agent's session goes into its own OpenCode database.
                tool_home: if let Some(dir) = tool_home_override {
                    dir
                } else if crate::lane::Tool::of(&change.backend)
                    == Some(crate::lane::Tool::OpenCode)
                {
                    clarp_backend::opencode_store::home(&actor.profile().dir)
                } else {
                    transit::tool_home(&change.backend, &crate::config::home())
                },
                cwd: record.cwd.clone(),
                now_ms,
                tool_version: change.tool_version.clone(),
                model: Some(change.model.clone()).filter(|model| !model.is_empty()),
                program: clarp_backend::program(&change.backend).map(std::path::PathBuf::from),
            };
            match writer.write(&carried, &place) {
                Ok(written) => {
                    if let Err(failed) = validate(&change.backend, &written) {
                        written.undo();
                        let refused = Refused::Failed {
                            stage: failed.stage(),
                            why: failed.why().to_string(),
                        };
                        return Ok((Err(refused), Outputs::default()));
                    }
                    Some(written)
                }
                Err(failed) => {
                    let refused = Refused::Failed {
                        stage: failed.stage(),
                        why: failed.why().to_string(),
                    };
                    return Ok((Err(refused), Outputs::default()));
                }
            }
        }
        _ => None,
    };
    change.progress.tell("registering");
    let session = written.as_ref().map(|written| written.session.clone());
    // A tool given no session opens its first turn with the record as it is carried now,
    // with the tools each answer used as quoted blocks.
    let opening = if written.is_none() {
        let quoted: Vec<(bool, String)> = kept
            .iter()
            .map(|one| (one.role == transit::Role::User, transit::with_quoted(one)))
            .collect();
        let quoted: Vec<(bool, &str)> = quoted
            .iter()
            .map(|(by_user, text)| (*by_user, text.as_str()))
            .collect();
        clarp_kernel::told::carried_opening(
            &change.shown_as.0,
            &change.shown_from,
            fitted.head.as_deref(),
            &quoted,
            change.budget,
        )
    } else {
        None
    };
    let user = kept
        .iter()
        .filter(|one| one.role == transit::Role::User)
        .count();
    let changed = Changed {
        backend_session: session.clone(),
        carried: kept.len(),
        user,
        assistant: kept.len() - user,
        omitted: from,
        summary: change
            .summary
            .as_ref()
            .filter(|_| fitted.summarized)
            .map(|summary| summary.by.word()),
    };
    change.progress.tell("switching");
    let (backend, model) = &change.shown_as;
    let row = done_row(backend, model, from, fitted.summarized);
    match actor.change_tool(
        &change.backend,
        clarp_kernel::agent::ToolSelection {
            model: change.model.clone(),
            effort: change.effort.clone(),
        },
        session,
        opening,
        &row,
        now_ms,
    ) {
        Ok((Ok(()), out)) => Ok((Ok(changed), out)),
        Ok((Err(why), _)) => {
            if let Some(written) = written {
                written.undo();
            }
            let refused = Refused::Failed {
                stage: "switching",
                why,
            };
            Ok((Err(refused), Outputs::default()))
        }
        Err(error) => {
            if let Some(written) = written {
                written.undo();
            }
            Err(error)
        }
    }
}

/// A move between two tools of one store (`agy` and `agy-acp`): the agent keeps the tool's
/// own conversation, and its next turn continues it natively. Nothing is read or written. Should
/// the tool no longer have it, the next turn finds so (`keeps`, or the tool's own answer that it
/// does not know it, which marks it), and the turn after begins anew with the Host's record.
fn in_the_same_store(
    actor: &mut Actor,
    change: &Change,
    now_ms: i64,
) -> Result<(Result<Changed, Refused>, Outputs), ActorError> {
    change.progress.tell("translating");
    let session = actor.status().backend_session;
    change.progress.tell("registering");
    change.progress.tell("switching");
    let (backend, model) = &change.shown_as;
    let row = format!("Now on {backend} · {model}. The same conversation goes on.");
    match actor.change_tool(
        &change.backend,
        clarp_kernel::agent::ToolSelection {
            model: change.model.clone(),
            effort: change.effort.clone(),
        },
        session.clone(),
        None,
        &row,
        now_ms,
    )? {
        (Ok(()), out) => {
            let changed = Changed {
                backend_session: session,
                carried: 0,
                user: 0,
                assistant: 0,
                omitted: 0,
                summary: None,
            };
            Ok((Ok(changed), out))
        }
        (Err(why), _) => Ok((
            Err(Refused::Failed {
                stage: "switching",
                why,
            }),
            Outputs::default(),
        )),
    }
}

