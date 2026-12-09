//! Reading a message: whether a person's words ask for work, and the title they give it.

pub fn valid_id(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 96 {
        return false;
    }
    let first = bytes[0];
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b':' | b'.'))
}

/// Normalize any legacy or alias status string to one of the 7 canonical statuses:
/// `captured`, `triaged`, `active`, `verify`, `blocked`, `done`, `closed`.
pub fn normalize_status(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "captured" | "open" | "new" | "inbox" => "captured",
        "triaged" | "triage" | "planned" | "assigned" => "triaged",
        "active" | "partial" | "in_progress" | "in-progress" | "running" | "working" => "active",
        "verify" | "verifying" | "review" | "in_review" | "in-review" => "verify",
        "blocked" | "paused" | "failed" | "limited" | "usage_limited" | "budget_limited" => {
            "blocked"
        }
        "done" | "completed" | "complete" | "answered" | "closed_with_evidence" => "done",
        "closed" | "closed_superseded" | "superseded" | "cancelled" | "canceled" | "merged" => {
            "closed"
        }
        _ => "captured",
    }
}

pub fn status_rank(status: &str) -> u8 {
    match status {
        "blocked" => 0,
        "verify" => 1,
        "active" => 2,
        "triaged" => 3,
        "captured" => 4,
        "done" => 5,
        "closed" => 6,
        _ => 7,
    }
}

pub fn clamp_progress(val: f64) -> f64 {
    if val.is_nan() {
        0.0
    } else {
        val.clamp(0.0, 1.0)
    }
}

/// Real progress ONLY: never fabricates percentages from status alone.
pub fn compute_progress(
    status: &str,
    completed_steps: usize,
    total_steps: usize,
    explicit_progress: Option<f64>,
    has_evidence: bool,
) -> Option<f64> {
    if total_steps > 0 {
        Some(clamp_progress(completed_steps as f64 / total_steps as f64))
    } else if let Some(explicit) = explicit_progress {
        Some(clamp_progress(explicit))
    } else if status == "done" && has_evidence {
        Some(1.0)
    } else {
        None
    }
}

pub const MEDIA_ATTACHMENT_EXTENSIONS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".webp", ".gif", ".heic", ".heif", ".bmp", ".tiff", ".tif", ".svg",
    ".mp4", ".mov", ".webm", ".mkv", ".m4a", ".mp3", ".wav", ".ogg", ".opus", ".aac", ".pdf",
];

pub fn is_local_attachment_path(token: &str) -> bool {
    let stripped = token.trim_matches(|c: char| {
        matches!(
            c,
            '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`' | ',' | ';'
        )
    });
    let path = stripped.strip_prefix("file://").unwrap_or(stripped);
    if path.len() <= 2 || (!path.starts_with('/') && !path.starts_with("~/")) {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if let Some((_, tail)) = lower.split_once("/uploads/")
        && !tail.is_empty()
    {
        return true;
    }
    if lower.starts_with("/tmp/")
        || lower.starts_with("/var/tmp/")
        || lower.starts_with("/private/tmp/")
        || lower.starts_with("/var/folders/")
    {
        return true;
    }
    if (lower.starts_with("/home/") || lower.starts_with("/users/") || lower.starts_with("~/"))
        && MEDIA_ATTACHMENT_EXTENSIONS
            .iter()
            .any(|ext| lower.ends_with(ext))
    {
        return true;
    }
    false
}

/// Removes inline local upload / temp / media attachment paths appended by clients
/// (for example `/home/.../.local/share/clarp-host/data/uploads/.../u-...jpg`)
/// while preserving ordinary source-code paths and user prose.
pub fn strip_attachment_paths(text: &str) -> String {
    text.lines()
        .filter_map(|line| {
            let kept: Vec<&str> = line
                .split_whitespace()
                .filter(|token| !is_local_attachment_path(token))
                .collect();
            if kept.is_empty() {
                None
            } else {
                Some(kept.join(" "))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn normalize_apostrophes(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '’' | '‘' | 'ʼ' => '\'',
            _ => c,
        })
        .collect()
}

pub fn tokenize_words(text: &str) -> Vec<String> {
    let normalized = normalize_apostrophes(text);
    let chars: Vec<char> = normalized.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();

    for (idx, &ch) in chars.iter().enumerate() {
        let keep_apostrophe = ch == '\''
            && idx > 0
            && idx + 1 < chars.len()
            && chars[idx - 1].is_alphanumeric()
            && chars[idx + 1].is_alphanumeric();
        if ch.is_alphanumeric() || keep_apostrophe {
            for lower in ch.to_lowercase() {
                current.push(lower);
            }
        } else if !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

pub fn split_sentences(text: &str) -> Vec<(String, bool)> {
    let chars: Vec<char> = text.chars().collect();
    let mut sentences = Vec::new();
    let mut current = String::new();
    let mut token_start = 0usize;

    for (idx, &ch) in chars.iter().enumerate() {
        if ch.is_whitespace() {
            token_start = idx + 1;
        }
        let token_prefix: String = chars[token_start..=idx].iter().collect();
        let in_url = token_prefix.starts_with("http://") || token_prefix.starts_with("https://");

        let is_sentence_break = match ch {
            '\n' | ';' | '!' => true,
            '?' => !in_url,
            '.' => {
                !in_url
                    && chars
                        .get(idx + 1)
                        .is_none_or(|next| next.is_whitespace() || matches!(next, '"' | '\'' | ')'))
            }
            _ => false,
        };

        if is_sentence_break {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                sentences.push((trimmed.to_string(), ch == '?'));
            }
            current.clear();
            token_start = idx + 1;
        } else {
            current.push(ch);
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        sentences.push((trimmed.to_string(), false));
    }
    sentences
}

/// Detects whether an agent's most recent reply ended with a question or choice prompt
/// so short user replies can be recognized as answers rather than standalone intentions.
pub fn agent_message_asks_question(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return false;
    }
    let tail_start = lines.len().saturating_sub(4);
    let tail_lines = &lines[tail_start..];
    for line in tail_lines {
        let stripped = line.trim_end_matches(|c: char| {
            matches!(c, '*' | '_' | '`' | '"' | '\'' | ')' | ']' | ' ')
        });
        if stripped.ends_with('?') {
            return true;
        }
    }
    let tail = normalize_apostrophes(&tail_lines.join(" ")).to_lowercase();
    const CHOICE_CUES: &[&str] = &[
        "which one",
        "which would you",
        "would you like",
        "do you want",
        "should i",
        "shall i",
        "want me to",
        "pick one",
        "choose one",
        "option 1",
        "option a",
        "let me know which",
        "let me know if you want",
        "what do you prefer",
        "which approach",
        "hvilken",
        "vil du at",
        "skal jeg",
        "ønsker du",
        "si ifra hvilken",
    ];
    CHOICE_CUES.iter().any(|cue| tail.contains(cue))
}

pub fn is_short_choice_pattern(words: &[String]) -> bool {
    if words.is_empty() || words.len() > 4 {
        return false;
    }
    let is_choice_token = |w: &str| {
        matches!(
            w,
            "1" | "2"
                | "3"
                | "4"
                | "5"
                | "a"
                | "b"
                | "c"
                | "d"
                | "e"
                | "one"
                | "two"
                | "three"
                | "first"
                | "second"
                | "third"
                | "last"
                | "første"
                | "andre"
                | "tredje"
        )
    };
    if matches!(
        words[0].as_str(),
        "option" | "choice" | "alternativ" | "number" | "nr"
    ) && words.get(1).is_some_and(|w| is_choice_token(w))
    {
        return words.get(2..).unwrap_or(&[]).iter().all(|w| {
            matches!(
                w.as_str(),
                "please" | "pls" | "thanks" | "takk" | "ok" | "okay"
            )
        });
    }
    if matches!(
        words[0].as_str(),
        "yes" | "yeah" | "yep" | "yup" | "ok" | "okay" | "sure" | "ja"
    ) && words.len() >= 2
    {
        let rest = words[1..].join(" ");
        if matches!(
            rest.as_str(),
            "both"
                | "either"
                | "all"
                | "all of them"
                | "both of them"
                | "do both"
                | "do all"
                | "do it"
                | "do that"
                | "go ahead"
                | "proceed"
                | "continue"
                | "try again"
                | "first"
                | "first one"
                | "second"
                | "second one"
                | "begge"
                | "begge to"
                | "kjør på"
                | "kjor pa"
                | "fortsett"
                | "gjør det"
                | "gjor det"
                | "gjør begge"
                | "please"
                | "takk"
        ) {
            return true;
        }
        if matches!(
            words[1].as_str(),
            "option" | "choice" | "alternativ" | "number" | "nr"
        ) && words.get(2).is_some_and(|w| is_choice_token(w))
        {
            return true;
        }
    }
    false
}


mod intent;
mod lexicon;
mod trivial;

pub use intent::{
    clause_has_imperative_action, has_bug_report_signal, has_explicit_agent_directive,
    has_feature_proposal_phrase, has_modal_or_desire_directive, has_standing_rule_signal,
    is_conditional_prefix_before, is_explanatory_prose_sentence, is_feature_proposal_question,
    is_modal_action_verb, is_polite_action_request, is_reply_to_agent_question,
    qualifies_as_intention, sentence_has_actionable_intent, starts_with_informational_opener,
    words_contains_action_modal_to, words_contains_non_conditional_phrase,
};
pub use lexicon::{
    is_action_verb, is_anaphoric_or_filler_object, is_bare_pronoun_command,
    is_noun_subject_followup,
};
pub use trivial::{
    is_discourse_filler, is_status_check_sentence, is_trivial_prompt, strip_leading_discourse,
    words_contains_phrase, words_starts_with,
};


pub fn derive_title_from_prompt(text: &str) -> String {
    let stripped = strip_attachment_paths(text);
    let effective = if stripped.trim().is_empty() {
        text.trim()
    } else {
        stripped.trim()
    };
    let first_line = effective
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(effective);
    let cleaned = first_line
        .trim_start_matches(['#', '-', '*', '>', ' '])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let source = if cleaned.is_empty() {
        effective
    } else {
        cleaned.as_str()
    };
    const MAX_CHARS: usize = 84;
    if source.chars().count() <= MAX_CHARS {
        return source.to_string();
    }
    let prefix: String = source.chars().take(MAX_CHARS).collect();
    if let Some(cut) = prefix.rfind(char::is_whitespace)
        && cut >= 24
    {
        format!("{}…", prefix[..cut].trim_end())
    } else {
        format!("{}…", prefix.trim_end())
    }
}

pub fn slugify_session_hint(owner: &str) -> String {
    let head = owner.split('(').next().unwrap_or(owner).trim();
    let mut out = String::new();
    let mut last_dash = false;
    for ch in head.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}
