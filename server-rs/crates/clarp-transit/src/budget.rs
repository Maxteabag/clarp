//! Carry-budget sizing, Codex context-window selection, summary truncation, and user-facing
//! transit receipt/failure wording.

/// Numerator of the default carry fraction (60% of the model context window).
pub const CARRY_RATIO_NUM: usize = 6;
/// Denominator of the default carry fraction (60% of the model context window).
pub const CARRY_RATIO_DEN: usize = 10;
/// Conservative characters-per-token estimate used when turning token windows into char budgets.
pub const SIGNS_PER_TOKEN: usize = 3;

/// Computes the character carry budget for a model context window of `tokens` (60% at 3 chars/token).
pub const fn budget_of_tokens(tokens: usize) -> usize {
    tokens * CARRY_RATIO_NUM / CARRY_RATIO_DEN * SIGNS_PER_TOKEN
}

/// Parsed fields from Codex's `config.toml` relevant to resolving `model_context_window`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodexWindowConfig {
    /// Active profile name (`profile = "..."`), if any.
    pub profile: Option<String>,
    /// Top-level `model = "..."`, if any.
    pub root_model: Option<String>,
    /// Top-level `model_context_window = N`, if any.
    pub root_window: Option<i64>,
    /// Active profile's `model = "..."`, if any.
    pub profile_model: Option<String>,
    /// Active profile's `model_context_window = N`, if any.
    pub profile_window: Option<i64>,
}

/// Resolves the positive context window configured for `model` (or `""` for the tool's default).
/// Returns `None` when a different specific model is requested or no positive window is configured.
pub fn codex_context_window(config: &CodexWindowConfig, model: &str) -> Option<usize> {
    let runs = config
        .profile
        .as_deref()
        .and(config.profile_model.as_deref())
        .or(config.root_model.as_deref());
    if !model.is_empty() && runs != Some(model) {
        return None;
    }
    let window = config
        .profile
        .as_deref()
        .and(config.profile_window)
        .or(config.root_window)?;
    usize::try_from(window).ok().filter(|window| *window > 0)
}

/// Computes the effective character carry budget from an optional configured token window,
/// fallback backend budget, and command-line argument cap when the target writes no session file.
pub fn effective_carry_budget(
    configured_tokens: Option<usize>,
    fallback_budget: usize,
    on_command_line: bool,
    cli_cap: usize,
) -> usize {
    let budget = configured_tokens.map_or(fallback_budget, budget_of_tokens);
    if on_command_line {
        budget.min(cli_cap)
    } else {
        budget
    }
}

/// Trims and truncates summary markdown text to at most `max_chars` Unicode scalar values.
pub fn truncate_summary_markdown(text: &str, max_chars: usize) -> String {
    text.trim().chars().take(max_chars).collect()
}

/// The transcript row shown when a cross-backend transit finishes.
pub fn done_row(backend: &str, model: &str, omitted: usize, summarized: bool) -> String {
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

/// The transcript row shown when a transit stays inside the same native session store.
pub fn same_store_done_row(backend: &str, model: &str) -> String {
    format!("Now on {backend} · {model}. The same conversation goes on.")
}

/// The transcript row shown when only model or effort changed on the same backend.
pub fn same_backend_done_row(model: &str) -> String {
    format!("Now on {model}.")
}

/// Plain-language failure reason for a transit stage.
pub fn plain_reason(stage: &str, backend: &str, shown: &str) -> String {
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

/// The transcript row shown when a transit fails and nothing changed.
pub fn fail_row(target_backend: &str, reason: &str, old_backend: &str, old_model: &str) -> String {
    format!(
        "Couldn't move to {target_backend}: {reason}. Still on {old_backend} · {old_model}."
    )
}
