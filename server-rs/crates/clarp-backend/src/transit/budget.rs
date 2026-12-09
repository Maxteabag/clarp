//! Context-window budgeting and older-turn summarization for backend transit.

use serde_json::json;

use super::{Role, Said, kept_from, with_quoted};

/// How many signs of the conversation are read at most to carry it: more than the largest
/// budget of any target ([`budget`]), so that what is left out is known.
pub const CARRIED_MOST: usize = 3_000_000;

/// How many signs a token is reckoned at. Prose has about four; code, JSON and paths fewer:
/// three keeps a budget on the safe side.
const SIGNS_PER_TOKEN: usize = 3;

/// How many tokens a model takes in: what its tool's catalogue says of it
/// (`context_tokens`), else what its tool's models take, as the tools say. A tool given more
/// than its model can hold would fail its next turn, or shorten what it was given at once.
pub fn context_tokens(backend: &str, model: &str) -> usize {
    let declared = crate::catalogue::declared(backend);
    let listed = declared["models"].as_array().and_then(|models| {
        models
            .iter()
            .find(|row| row["id"] == model)
            .and_then(|row| row["context_tokens"].as_u64())
    });
    if let Some(tokens) = listed.and_then(|tokens| usize::try_from(tokens).ok()) {
        return tokens;
    }
    match backend {
        "claude" if model.contains("[1m]") => 1_000_000,
        "claude" => 200_000,
        "codex" => 272_000,
        "grok" => 256_000,
        "agy" | "agy-acp" => 1_000_000,
        _ => 128_000,
    }
}

/// How many signs of the conversation are carried into a model at most: about 60% of what it
/// takes in, the rest left for the tool's own instructions and the turns to come.
pub fn budget(backend: &str, model: &str) -> usize {
    budget_of_tokens(context_tokens(backend, model))
}

/// The budget of a model that takes in `tokens`: about 60% of it, in signs.
pub fn budget_of_tokens(tokens: usize) -> usize {
    tokens * 6 / 10 * SIGNS_PER_TOKEN
}

/// How long the summary of what did not fit may be, in signs: what it is asked for is much
/// shorter, and what is longer is cut.
pub const SUMMARY_MOST: usize = 16_000;

/// Who wrote the summary of what did not fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryBy {
    /// The agent itself, in one more turn on its old tool just before it moved.
    Agent,
    /// Another model, of this name, from the Host's record.
    Model(String),
}

impl SummaryBy {
    /// As an app is told it.
    pub fn word(&self) -> &'static str {
        match self {
            SummaryBy::Agent => "agent",
            SummaryBy::Model(_) => "model",
        }
    }
}

/// A summary of the oldest part of a conversation, which did not fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub text: String,
    pub by: SummaryBy,
}

/// What is carried of a conversation within a budget: from which thing that was said it is
/// carried as it was, and what stands at its head when something older did not fit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fitted {
    pub from: usize,
    /// The summary of what did not fit, or a note that it was left out.
    pub head: Option<String>,
    pub summarized: bool,
}

/// What of `said` is carried within `budget` signs, from the tool `from` (as a person reads
/// it) to `to`: all of it where it fits; else its newest part, under the `summary` of the
/// older part where there is one, else under a note that the older part was left out.
pub fn fitted(
    said: &[Said],
    budget: usize,
    summary: Option<&Summary>,
    from: &str,
    to: &str,
) -> Fitted {
    let whole = kept_from(said, budget);
    if whole == 0 {
        return Fitted {
            from: 0,
            head: None,
            summarized: false,
        };
    }
    let at = kept_from(said, budget.saturating_sub(SUMMARY_MOST + 1_000));
    let turns = match at {
        1 => "oldest turn".to_string(),
        n => format!("{n} oldest turns"),
    };
    let head = match summary.filter(|summary| !summary.text.trim().is_empty()) {
        Some(summary) => {
            let who = match &summary.by {
                SummaryBy::Agent => "the agent itself, just before the move".to_string(),
                SummaryBy::Model(model) => format!("{model}, from Clarp's record"),
            };
            let text: String = summary.text.trim().chars().take(SUMMARY_MOST).collect();
            format!(
                "[Clarp: this conversation moved from {from} to {to}. Its {turns} did not fit \
                 and are summarized here; what follows the summary is carried as it was. \
                 Summary, written by {who}:]\n\n{text}"
            )
        }
        None => format!(
            "[Clarp: this conversation moved from {from} to {to}. Its {turns} did not fit and \
             were left out: no summary of them could be written. What follows is its most \
             recent part.]"
        ),
    };
    Fitted {
        from: at,
        summarized: summary.is_some_and(|summary| !summary.text.trim().is_empty()),
        head: Some(head),
    }
}

/// What a writer is given of `said` as it was [`fitted`]: the head first, as something the
/// user said, then the newest part.
pub fn with_head(said: &[Said], fitted: &Fitted) -> Vec<Said> {
    let kept = &said[fitted.from..];
    let mut carried = Vec::with_capacity(kept.len() + 1);
    if let Some(head) = &fitted.head {
        let at_ms = kept.first().map_or(0, |one| one.at_ms);
        carried.push(Said::new(Role::User, head.clone(), at_ms));
    }
    carried.extend_from_slice(kept);
    carried
}

/// What another model is asked when the agent cannot summarize its own conversation, with
/// the shape of its answer: the older part of the conversation, as quoted blocks, newest
/// last, as much of its end as `most` signs hold.
pub fn summary_reading(older: &[Said], most: usize) -> (String, String, String) {
    let mut blocks: Vec<String> = Vec::new();
    let mut size = 0usize;
    for one in older.iter().rev() {
        let who = match one.role {
            Role::User => "User",
            Role::Assistant => "Assistant",
        };
        let block = format!("{who}: {}", with_quoted(one));
        size += block.chars().count() + 2;
        if size > most && !blocks.is_empty() {
            break;
        }
        blocks.push(block);
    }
    blocks.reverse();
    let instructions = SUMMARY_ASK.to_string();
    let asked = format!("The conversation:\n\n{}", blocks.join("\n\n"));
    let schema = json!({
        "type": "object",
        "properties": {"summary": {"type": "string"}},
        "required": ["summary"],
        "additionalProperties": false,
    })
    .to_string();
    (instructions, asked, schema)
}

/// What a summary of the older part of a conversation is to hold.
pub const SUMMARY_ASK: &str = "Summarize this conversation between a user and an AI agent \
for the agent, which goes on with it without having it. Keep what it needs to go on: what \
the user wants and asked it to remember, decisions made and why, facts learned, files, paths, \
commands, ids and names that matter, what was done and what is still open. Leave out \
pleasantries and what no longer matters. At most 1,500 words, plain text.";

/// What the agent itself is asked, in one more turn on its old tool, just before it moves:
/// the summary of its conversation up to its newest part, which goes along as it was.
pub fn summary_turn(to: &str, newest_begins: &str) -> String {
    let begins: String = newest_begins
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let begins: String = begins.chars().take(160).collect();
    format!(
        "[Clarp] You are about to move to {to}. Your conversation is too long to carry whole: \
         its older part will be replaced by a summary that you write now, and its newest part, \
         from the message that begins \u{201c}{begins}\u{201d}, goes along as it was. Write that \
         summary of everything before it, for yourself, to go on from: what the user wants and \
         asked you to remember, decisions made and why, facts learned, files, paths, commands, \
         ids and names that matter, what was done and what is still open. Do not use any tool \
         and do not change anything: answer with the summary alone, at most 1,500 words, \
         plain text."
    )
}
