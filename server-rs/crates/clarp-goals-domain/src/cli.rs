//! Pure `clarp-goal` CLI argument parsing, plan ownership helpers, and tool refusal formatting.

use std::fmt::Display;

use serde_json::Value;

/// Usage banner printed when `clarp-goal` cannot parse its command-line arguments.
pub const USAGE: &str = "usage: agent_tasks.py create SESSION PLAN_ID TITLE JSON_ITEMS | \
update RETURNED_PLAN_ID ITEM_ID STATUS [DETAIL] | \
finish RETURNED_PLAN_ID [STATUS] (a plan without a goal) | show SESSION | list SESSION | \
goal SESSION ALIAS TITLE JSON_ITEMS JSON_GOAL | get PLAN_ID | \
complete PLAN_ID REVISION (finishes a goal) | \
checkpoint|replan|pause|resume|cancel|block|supersede|dependency|enroll|add_step|\
document|rebind PLAN_ID REVISION JSON_DATA | read PLAN_ID NAME [REVISION] | \
act PLAN_ID REVISION ACTION JSON_DATA | step PLAN_ID REVISION ITEM STATUS [DETAIL] | \
subgoal PLAN_ID add|update JSON | ledger PLAN_ID [AFTER_EVENT] | \
receipts PLAN_ID [LIMIT] | bookkeeping observe DELEGATION [JSON_OPTIONS] | \
bookkeeping record DELEGATION PLAN_ID WAKE_ID JSON_BATCH";

/// Standalone action verbs accepted by `clarp-goal <verb> PLAN_ID REVISION JSON_DATA`.
pub const GOAL_ACTIONS: [&str; 12] = [
    "checkpoint",
    "replan",
    "pause",
    "resume",
    "cancel",
    "block",
    "supersede",
    "dependency",
    "enroll",
    "add_step",
    "document",
    "rebind",
];

/// Tool exit code when the Goal keeper's write is refused because the owner moved ahead.
pub const EXIT_OWNER_AHEAD: i32 = 75;

/// Tool exit code when the Goal keeper's write is refused because the goal is closed.
pub const EXIT_CLOSED: i32 = 76;

/// Prefix prepended to `clarp-goal` refusal messages on stderr.
pub const TOOL_ERROR_PREFIX: &str = "agent_tasks: ";

/// Payload written by the Goal keeper beside a goal owner's own records.
#[derive(Debug, Clone, PartialEq)]
pub struct Written {
    /// The plan's revision as the keeper read it.
    pub seen_revision: i64,
    /// The steps to move, each by its full id: `(item_id, status, detail)`.
    pub steps: Vec<(String, String, String)>,
    pub progress: String,
    pub next_work: String,
    pub model: String,
    pub source_refs: Vec<String>,
    /// Where the next update reads from.
    pub through_ms: i64,
    pub through_event: i64,
    pub janitor_agent_id: String,
}

/// Parsed `clarp-goal` request.
#[derive(Debug, Clone, PartialEq)]
pub enum Ask {
    /// A new plan for a session, with an optional durable goal specification.
    Create {
        session: String,
        alias: String,
        title: String,
        items: Value,
        goal: Option<Value>,
    },
    Get {
        plan_id: String,
    },
    List {
        session: String,
    },
    /// The plan a session is actively working.
    Show {
        session: String,
    },
    /// A step status update. Without a revision this uses the legacy non-goal form.
    Step {
        plan_id: String,
        item: String,
        revision: Option<i64>,
        status: String,
        detail: Option<String>,
    },
    /// Closes a plan or completes a goal.
    Finish {
        plan_id: String,
        status: String,
        revision: Option<i64>,
    },
    /// Owner-initiated goal action.
    Act {
        plan_id: String,
        revision: i64,
        action: String,
        data: Value,
    },
    /// User-initiated goal action through a client app (includes setting a criterion aside).
    UserAct {
        plan_id: String,
        revision: i64,
        action: String,
        data: Value,
    },
    Ledger {
        plan_id: String,
        after: i64,
    },
    /// Reads a goal document (latest or specific revision).
    Read {
        plan_id: String,
        name: String,
        revision: Option<i64>,
    },
    /// Goal keeper write beside the owner's own record.
    Keeper {
        plan_id: String,
        written: Box<Written>,
    },
    /// Goal keeper receipts for a plan.
    Receipts {
        plan_id: String,
        limit: Option<i64>,
    },
    Subgoal {
        plan_id: String,
        action: String,
        data: Value,
    },
    /// A subcommand not supported by the current Host surface.
    NotHere {
        verb: String,
    },
}

/// Identifies which agent owns or is targeted by an [`Ask`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum About<'a> {
    /// The agent with this session name.
    Session(&'a str),
    /// The agent that owns this plan ID.
    Plan(&'a str),
    Nobody,
}

/// Extracts the owning agent ID prefix from a `plan_id` (`<agent_id>:<alias>:<seq>`).
pub fn owner_of(plan_id: &str) -> &str {
    plan_id.split(':').next().unwrap_or("")
}

impl Ask {
    pub fn about(&self) -> About<'_> {
        match self {
            Self::Create { session, .. } | Self::List { session } | Self::Show { session } => {
                About::Session(session)
            }
            Self::Subgoal { plan_id, .. }
            | Self::Ledger { plan_id, .. }
            | Self::Get { plan_id }
            | Self::Step { plan_id, .. }
            | Self::Finish { plan_id, .. }
            | Self::Act { plan_id, .. }
            | Self::UserAct { plan_id, .. }
            | Self::Keeper { plan_id, .. }
            | Self::Receipts { plan_id, .. }
            | Self::Read { plan_id, .. } => About::Plan(plan_id),
            Self::NotHere { .. } => About::Nobody,
        }
    }
}

/// Error returned when `clarp-goal` CLI arguments cannot be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub exit: i32,
    pub message: String,
}

/// Formats a refusal message with the canonical `agent_tasks: ` prefix.
pub fn format_refusal(why: impl Display) -> String {
    format!("{TOOL_ERROR_PREFIX}{why}")
}

/// Strips the canonical `agent_tasks: ` prefix from tool stderr for HTTP responses.
pub fn strip_tool_prefix(stderr: &str) -> &str {
    let trimmed = stderr.trim();
    trimmed.strip_prefix(TOOL_ERROR_PREFIX).unwrap_or(trimmed)
}

fn parse_i64(given: &str) -> Result<i64, ParseError> {
    given.trim().parse().map_err(|_| ParseError {
        exit: 1,
        message: format_refusal(format!(
            "invalid literal for int() with base 10: '{given}'"
        )),
    })
}

fn parse_json(given: &str) -> Result<Value, ParseError> {
    serde_json::from_str(given).map_err(|err| ParseError {
        exit: 1,
        message: format_refusal(err),
    })
}

/// Parses `clarp-goal` CLI arguments (without argv[0]) into an [`Ask`].
pub fn parse_argv(argv: &[String]) -> Result<Ask, ParseError> {
    let args: Vec<&str> = argv.iter().map(String::as_str).collect();
    let Some((&verb, rest)) = args.split_first() else {
        return Err(ParseError {
            exit: 2,
            message: USAGE.to_string(),
        });
    };
    let text = |given: &&str| (*given).to_string();
    Ok(match (verb, rest) {
        ("receipts", [plan_id, limit @ ..]) if limit.len() <= 1 => Ask::Receipts {
            plan_id: text(plan_id),
            limit: limit.first().map(|given| parse_i64(given)).transpose()?,
        },
        ("ledger", [plan_id, rest @ ..]) if rest.len() <= 1 => Ask::Ledger {
            plan_id: text(plan_id),
            after: rest.first().map(|v| parse_i64(v)).transpose()?.unwrap_or(0),
        },
        ("subgoal", [plan_id, action, data]) => Ask::Subgoal {
            plan_id: text(plan_id),
            action: text(action),
            data: parse_json(data)?,
        },
        ("bookkeeping", _) => Ask::NotHere {
            verb: verb.to_string(),
        },
        ("create" | "goal", [session, alias, title, items, goal]) => Ask::Create {
            session: text(session),
            alias: text(alias),
            title: text(title),
            items: parse_json(items)?,
            goal: Some(parse_json(goal)?),
        },
        (action, [plan_id, revision, data]) if GOAL_ACTIONS.contains(&action) => Ask::Act {
            plan_id: text(plan_id),
            revision: parse_i64(revision)?,
            action: action.to_string(),
            data: parse_json(data)?,
        },
        ("act", [plan_id, revision, action, data]) => Ask::Act {
            plan_id: text(plan_id),
            revision: parse_i64(revision)?,
            action: text(action),
            data: parse_json(data)?,
        },
        ("step", [plan_id, revision, item, status, detail @ ..]) if detail.len() <= 1 => {
            Ask::Step {
                plan_id: text(plan_id),
                item: text(item),
                revision: Some(parse_i64(revision)?),
                status: text(status),
                detail: detail.first().map(text),
            }
        }
        ("complete", [plan_id, revision]) => Ask::Finish {
            plan_id: text(plan_id),
            status: "completed".to_string(),
            revision: Some(parse_i64(revision)?),
        },
        ("list", [session]) => Ask::List {
            session: text(session),
        },
        ("read", [plan_id, name, revision @ ..]) if revision.len() <= 1 => Ask::Read {
            plan_id: text(plan_id),
            name: text(name),
            revision: revision
                .first()
                .map(|given| parse_i64(given))
                .transpose()?,
        },
        ("get", [plan_id]) => Ask::Get {
            plan_id: text(plan_id),
        },
        ("create", [session, alias, title, items]) => Ask::Create {
            session: text(session),
            alias: text(alias),
            title: text(title),
            items: parse_json(items)?,
            goal: None,
        },
        ("update", [plan_id, item, status, detail @ ..]) if detail.len() <= 1 => Ask::Step {
            plan_id: text(plan_id),
            item: text(item),
            revision: None,
            status: text(status),
            detail: detail.first().map(text),
        },
        ("finish", [plan_id, status @ ..]) if status.len() <= 1 => Ask::Finish {
            plan_id: text(plan_id),
            status: status.first().map_or_else(|| "completed".to_string(), text),
            revision: None,
        },
        ("show", [session]) => Ask::Show {
            session: text(session),
        },
        _ => {
            return Err(ParseError {
                exit: 2,
                message: USAGE.to_string(),
            });
        }
    })
}
