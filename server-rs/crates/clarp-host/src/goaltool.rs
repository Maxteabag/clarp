//! The goal tool's words: what `clarp-goal` is asked on its command line, and what it prints.
//!
//! The rules are in [`clarp_kernel::goals`]. Here the arguments are read as the Python Host's
//! `scripts/agent_tasks.py` reads them, and the answers are printed as it prints them: skills
//! call the tool by name and read what it says. Nothing here knows of a Host: an [`Ask`] is
//! answered from an agent's book, and the answer says what is to be written.

use std::fmt::Display;

pub use clarp_goals_domain::cli::{
    About, Ask, EXIT_CLOSED as CLOSED, EXIT_OWNER_AHEAD as OWNER_AHEAD, USAGE, Written, owner_of,
};
use clarp_kernel::goals::{Change, GoalBook, NotUpdated, Owner, Update, World, item_key};
use serde_json::Value;

use crate::tools::{NOT_HERE, ToolAnswer};

fn refused(why: impl Display) -> ToolAnswer {
    ToolAnswer::said(1, clarp_goals_domain::cli::format_refusal(why))
}

pub(crate) fn subgoal(
    book: &GoalBook,
    plan_id: &str,
    action: &str,
    data: &Value,
    verified: Option<&str>,
    now: i64,
) -> (
    ToolAnswer,
    Option<(Change, clarp_kernel::goals::ledger::Event)>,
) {
    match book.owner_subgoal(plan_id, action, data, verified, now) {
        Ok((change, event)) => {
            let said =
                printed(&serde_json::json!({"plan_id":plan_id,"subgoals":*change.plan.subgoals}));
            (said, Some((change, event)))
        }
        Err(why) => (
            ToolAnswer::said(why.tool_exit(), format!("agent_tasks: {why}")),
            None,
        ),
    }
}

fn printed(value: &Value) -> ToolAnswer {
    ToolAnswer::printed(0, value.to_string())
}

/// Reads the tool's arguments, without its own name. The error is what the tool says when
/// it cannot.
pub fn parse(argv: &[String]) -> Result<Ask, ToolAnswer> {
    clarp_goals_domain::cli::parse_argv(argv).map_err(|err| ToolAnswer::said(err.exit, err.message))
}

/// Answers the tool from its owner's book: what it prints, and the change that is to be
/// written before it is printed.
pub fn answer(
    book: &GoalBook,
    owner: Owner<'_>,
    ask: &Ask,
    world: &mut World<'_>,
) -> (ToolAnswer, Option<Change>) {
    let now = world.now_ms;
    let changed = match ask {
        Ask::Subgoal {
            plan_id,
            action,
            data,
        } => {
            let (said, written) = subgoal(book, plan_id, action, data, None, now);
            return (said, written.map(|(change, _)| change));
        }
        Ask::Ledger { plan_id, after } => {
            return (
                printed(
                    &serde_json::json!({"plan_id":plan_id,"events":[],"next_after":after,"has_more":false}),
                ),
                None,
            );
        }
        Ask::Get { plan_id } => {
            let plan = book.get(plan_id, now).unwrap_or(Value::Null);
            return (printed(&plan), None);
        }
        Ask::List { .. } => return (printed(&book.list(now)), None),
        Ask::Show { .. } => return (printed(&book.show(now)), None),
        Ask::Read {
            plan_id,
            name,
            revision,
        } => {
            let said = match book.read(plan_id, name, *revision) {
                Ok(document) => printed(&document),
                Err(why) => refused(why),
            };
            return (said, None);
        }
        Ask::Keeper { plan_id, written } => {
            if book
                .plan(plan_id)
                .is_none_or(|plan| plan.status != "active")
            {
                let said = format!("agent_tasks: {}", NotUpdated::Closed.said());
                return (ToolAnswer::said(CLOSED, said), None);
            }
            let update = Update {
                seen_revision: written.seen_revision,
                steps: &written.steps,
                progress: &written.progress,
                next_work: &written.next_work,
                model: &written.model,
                source_refs: &written.source_refs,
                through_ms: written.through_ms,
                through_event: written.through_event,
                janitor_agent_id: &written.janitor_agent_id,
            };
            return match book.updater(plan_id, &update, now) {
                Ok((change, changed)) => {
                    let said = serde_json::json!({ "changed_steps": changed, "stored": true });
                    (printed(&said), Some(change))
                }
                Err(why) => {
                    let exit = match why {
                        NotUpdated::OwnerAhead => OWNER_AHEAD,
                        NotUpdated::Closed => CLOSED,
                        NotUpdated::Invalid(_) => 1,
                    };
                    let said = format!("agent_tasks: {}", why.said());
                    (ToolAnswer::said(exit, said), None)
                }
            };
        }
        Ask::Receipts { .. } => return (printed(&Value::Array(Vec::new())), None),
        Ask::NotHere { verb } => {
            let said = ToolAnswer::said(
                NOT_HERE,
                format!(
                    "clarp-goal {verb}: not available on this Host yet (the Rust Host). \
                     Nothing was done."
                ),
            );
            return (said, None);
        }
        Ask::Create {
            alias,
            title,
            items,
            goal,
            ..
        } => book.create(owner, alias, title, items, goal.as_ref(), world),
        Ask::Step {
            plan_id,
            item,
            revision,
            status,
            detail,
        } => {
            let item_id = item_key(plan_id, item, world.token_hex);
            book.step(&item_id, *revision, status, detail.as_deref(), now)
        }
        Ask::Finish {
            plan_id,
            status,
            revision,
        } => book.finish(plan_id, status, "", *revision, now),
        Ask::Act {
            plan_id,
            revision,
            action,
            data,
        } => book.act(plan_id, *revision, action, data, world),
        Ask::UserAct {
            plan_id,
            revision,
            action,
            data,
        } => book.act_for_user(plan_id, *revision, action, data, world),
    };
    match changed {
        Ok(change) => (printed(&book.shown(&change, now)), Some(change)),
        Err(why) => (refused(why), None),
    }
}

/// Why the tool refused, without the tool's name before it: what a route answers with.
pub fn refusal(said: &ToolAnswer) -> &str {
    clarp_goals_domain::cli::strip_tool_prefix(&said.stderr)
}

/// What the tool says when there is nobody to ask: no agent has that session name, or no
/// agent owns that plan.
pub fn nobody(ask: &Ask, now_ms: i64) -> ToolAnswer {
    if matches!(ask, Ask::Create { .. }) {
        return refused("agent session not found");
    }
    let owner = Owner {
        agent_id: "",
        session: "",
    };
    let mut world = World {
        now_ms,
        native_session: "",
        queue_revision: 0,
        token_hex: &mut |bytes| "0".repeat(bytes * 2),
        has_job: &|_, _| false,
    };
    answer(&GoalBook::new(), owner, ask, &mut world).0
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn args(given: &[&str]) -> Vec<String> {
        given.iter().map(|arg| (*arg).to_string()).collect()
    }

    #[test]
    fn the_arguments_are_read_as_the_python_tool_reads_them() {
        let ask = parse(&args(&[
            "checkpoint",
            "a:ship:01",
            "7",
            "{\"progress\":\"x\"}",
        ]))
        .unwrap();
        assert!(matches!(&ask, Ask::Act { action, revision: 7, .. } if action == "checkpoint"));
        assert_eq!(ask.about(), About::Plan("a:ship:01"));
        assert_eq!(owner_of("a:ship:01"), "a");

        let ask = parse(&args(&["create", "vera", "ship", "Ship", "[]", "{}"])).unwrap();
        assert!(matches!(&ask, Ask::Create { goal: Some(_), .. }));
        assert_eq!(ask.about(), About::Session("vera"));
        let ask = parse(&args(&["create", "vera", "ship", "Ship", "[]"])).unwrap();
        assert!(matches!(&ask, Ask::Create { goal: None, .. }));

        let ask = parse(&args(&[
            "step",
            "p",
            "3",
            "probe",
            "completed",
            "It behaves",
        ]))
        .unwrap();
        assert!(matches!(
            &ask,
            Ask::Step {
                revision: Some(3),
                detail: Some(_),
                ..
            }
        ));
        let ask = parse(&args(&["update", "p", "probe", "completed"])).unwrap();
        assert!(matches!(
            &ask,
            Ask::Step {
                revision: None,
                detail: None,
                ..
            }
        ));
        let ask = parse(&args(&["finish", "p"])).unwrap();
        assert!(
            matches!(&ask, Ask::Finish { status, revision: None, .. } if status == "completed")
        );
        let ask = parse(&args(&["read", "p", "notes.md", "2"])).unwrap();
        assert!(matches!(
            &ask,
            Ask::Read {
                revision: Some(2),
                ..
            }
        ));
    }

    #[test]
    fn what_cannot_be_read_is_said_with_the_tools_exit_codes() {
        assert_eq!(parse(&[]).unwrap_err().exit, 2);
        assert_eq!(parse(&args(&["frobnicate", "p"])).unwrap_err().exit, 2);
        assert_eq!(parse(&args(&["checkpoint", "p", "1"])).unwrap_err().exit, 2);
        let said = parse(&args(&["checkpoint", "p", "one", "{}"])).unwrap_err();
        assert_eq!(said.exit, 1);
        assert_eq!(
            said.stderr.trim(),
            "agent_tasks: invalid literal for int() with base 10: 'one'"
        );
        assert_eq!(
            parse(&args(&["checkpoint", "p", "1", "not json"]))
                .unwrap_err()
                .exit,
            1
        );
        // A ledger read of an unknown plan returns an empty page.
        let ask = parse(&args(&["ledger", "p"])).unwrap();
        let page = nobody(&ask, 0);
        assert_eq!(page.exit, 0);
        assert_eq!(
            serde_json::from_str::<Value>(&page.stdout).unwrap(),
            serde_json::json!({"plan_id":"p","events":[],"has_more":false,"next_after":0})
        );
        // The keeper's receipts of a goal are asked for by the goal, with how many.
        let ask = parse(&args(&["receipts", "a:ship:01", "5"])).unwrap();
        assert!(matches!(&ask, Ask::Receipts { limit: Some(5), .. }));
        assert_eq!(ask.about(), About::Plan("a:ship:01"));
        assert_eq!(nobody(&ask, 0).stdout.trim(), "[]");
        assert_eq!(
            parse(&args(&["receipts", "p", "five"])).unwrap_err().exit,
            1
        );
    }

    #[test]
    fn the_keepers_write_is_refused_by_its_kind() {
        let owner = Owner {
            agent_id: "a",
            session: "vera",
        };
        let mut token = |bytes: usize| "0".repeat(bytes * 2);
        let mut world = World {
            now_ms: 1_000,
            native_session: "",
            queue_revision: 0,
            token_hex: &mut token,
            has_job: &|_, _| false,
        };
        let mut book = GoalBook::new();
        let done = |book: &mut GoalBook, ask: &Ask, world: &mut World<'_>| {
            let (said, change) = answer(book, owner, ask, world);
            if let Some(change) = &change {
                let record = book.record(change, world.now_ms);
                book.apply(&record);
            }
            said
        };
        let items = r#"[{"id": "probe", "title": "Probe"}]"#;
        let goal = r#"{"outcome": "Shipped", "criteria": ["It runs"], "limits": "None"}"#;
        let create = parse(&args(&["create", "vera", "ship", "Ship", items, goal])).unwrap();
        let made: Value =
            serde_json::from_str(&done(&mut book, &create, &mut world).stdout).unwrap();
        let plan_id = made["plan_id"].as_str().unwrap().to_string();
        let keeper = |seen_revision: i64| Ask::Keeper {
            plan_id: plan_id.clone(),
            written: Box::new(Written {
                seen_revision,
                steps: vec![(
                    format!("{plan_id}:probe"),
                    "in_progress".to_string(),
                    String::new(),
                )],
                progress: "Probing.".to_string(),
                next_work: String::new(),
                model: "m".to_string(),
                source_refs: Vec::new(),
                through_ms: 900,
                through_event: 1,
                janitor_agent_id: "k".to_string(),
            }),
        };
        // The owner changed the plan since: by a number of its own, and in the tool's words.
        let ahead = done(&mut book, &keeper(7), &mut world);
        assert_eq!(
            (ahead.exit, ahead.stderr.trim()),
            (
                OWNER_AHEAD,
                "agent_tasks: plan changed; reload before editing"
            )
        );
        // As it was read: written, and the steps that changed are printed.
        let written = done(&mut book, &keeper(0), &mut world);
        let printed: Value = serde_json::from_str(&written.stdout).unwrap();
        assert_eq!(written.exit, 0);
        assert_eq!(printed["stored"], true);
        assert_eq!(printed["changed_steps"][0]["from"], "pending");
        assert_eq!(keeper(0).about(), About::Plan(&plan_id));
        // A goal that is closed.
        let cancel = parse(&args(&[
            "cancel",
            &plan_id,
            "0",
            r#"{"reason": "Not needed"}"#,
        ]));
        assert_eq!(done(&mut book, &cancel.unwrap(), &mut world).exit, 0);
        let closed = done(&mut book, &keeper(1), &mut world);
        assert_eq!(
            (closed.exit, closed.stderr.trim()),
            (CLOSED, "agent_tasks: goal is closed")
        );
    }

    #[test]
    fn with_nobody_to_ask_the_tool_says_what_the_python_tool_says() {
        let get = parse(&args(&["get", "nobody:ship:01"])).unwrap();
        assert_eq!(nobody(&get, 0).stdout.trim(), "null");
        let list = parse(&args(&["list", "nobody"])).unwrap();
        assert_eq!(nobody(&list, 0).stdout.trim(), "[]");
        let show = parse(&args(&["show", "nobody"])).unwrap();
        assert_eq!(nobody(&show, 0).stdout.trim(), "{}");
        let create = parse(&args(&["create", "nobody", "ship", "Ship", "[]", "{}"])).unwrap();
        assert_eq!(
            nobody(&create, 0).stderr.trim(),
            "agent_tasks: agent session not found"
        );
        let act = parse(&args(&["pause", "nobody:ship:01", "0", "{}"])).unwrap();
        assert_eq!(
            nobody(&act, 0).stderr.trim(),
            "agent_tasks: task plan not found"
        );
        let step = parse(&args(&[
            "step",
            "nobody:ship:01",
            "0",
            "probe",
            "completed",
        ]))
        .unwrap();
        assert_eq!(
            nobody(&step, 0).stderr.trim(),
            "agent_tasks: task item not found"
        );
    }
}
