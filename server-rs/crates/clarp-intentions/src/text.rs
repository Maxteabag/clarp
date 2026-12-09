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

/// Returns true for empty messages, attachment-only messages, emoji/punctuation-only
/// messages, bare control slash commands, and trivial acknowledgements, reactions,
/// or short choice replies that should not spawn or pollute intentions.
pub fn is_trivial_prompt(text: &str) -> bool {
    let stripped = strip_attachment_paths(text);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return true;
    }
    if !trimmed.chars().any(char::is_alphanumeric) {
        return true;
    }
    if trimmed.starts_with('/') && !trimmed.contains(char::is_whitespace) {
        return matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "/compact"
                | "/clear"
                | "/reset"
                | "/status"
                | "/help"
                | "/stop"
                | "/model"
                | "/exit"
                | "/quit"
                | "/new"
                | "/resume"
                | "/login"
                | "/logout"
                | "/usage"
                | "/cost"
        );
    }
    let words = tokenize_words(trimmed);
    if words.is_empty() {
        return true;
    }
    if is_short_choice_pattern(&words) {
        return true;
    }
    let joined = words.join(" ");
    let no_apostrophe = joined.replace('\'', "");
    let is_exact_trivial = |s: &str| {
        matches!(
            s,
            "" | "ok"
                | "okay"
                | "okey"
                | "k"
                | "kk"
                | "y"
                | "yes"
                | "yep"
                | "yup"
                | "yeah"
                | "ya"
                | "sure"
                | "nice"
                | "great"
                | "good"
                | "cool"
                | "fine"
                | "thanks"
                | "thank you"
                | "thx"
                | "ty"
                | "cheers"
                | "ack"
                | "got it"
                | "sounds good"
                | "looks good"
                | "lgtm"
                | "agreed"
                | "perfect"
                | "awesome"
                | "amazing"
                | "brilliant"
                | "sweet"
                | "love it"
                | "alright"
                | "all right"
                | "fair enough"
                | "makes sense"
                | "understood"
                | "i see"
                | "gotcha"
                | "roger"
                | "copy"
                | "true"
                | "right"
                | "correct"
                | "exactly"
                | "indeed"
                | "definitely"
                | "absolutely"
                | "maybe"
                | "perhaps"
                | "not sure"
                | "idk"
                | "i dont know"
                | "no idea"
                | "done"
                | "no"
                | "nope"
                | "nah"
                | "nevermind"
                | "never mind"
                | "nvm"
                | "forget it"
                | "skip"
                | "pass"
                | "cancel"
                | "stop"
                | "wait"
                | "hold on"
                | "one sec"
                | "sec"
                | "moment"
                | "huh"
                | "what"
                | "wat"
                | "wut"
                | "why"
                | "how"
                | "who"
                | "where"
                | "when"
                | "really"
                | "seriously"
                | "wait what"
                | "excuse me"
                | "pardon"
                | "sorry"
                | "oops"
                | "my bad"
                | "hm"
                | "hmm"
                | "hmmm"
                | "uh"
                | "uhh"
                | "um"
                | "umm"
                | "ah"
                | "ahh"
                | "oh"
                | "ohh"
                | "ooh"
                | "aha"
                | "wow"
                | "whoa"
                | "damn"
                | "lol"
                | "lmao"
                | "haha"
                | "hahaha"
                | "hehe"
                | "hi"
                | "hello"
                | "hey"
                | "yo"
                | "sup"
                | "morning"
                | "good morning"
                | "good night"
                | "bye"
                | "gn"
                | "both"
                | "either"
                | "neither"
                | "all"
                | "all of them"
                | "both of them"
                | "none"
                | "none of them"
                | "yes both"
                | "yes do both"
                | "do both"
                | "do all"
                | "do it"
                | "do that"
                | "go"
                | "go ahead"
                | "go for it"
                | "go ahead with both"
                | "proceed"
                | "continue"
                | "keep going"
                | "carry on"
                | "resume"
                | "try again"
                | "retry"
                | "again"
                | "same"
                | "that one"
                | "this one"
                | "the first"
                | "the second"
                | "the third"
                | "the last"
                | "first"
                | "second"
                | "third"
                | "last"
                | "first one"
                | "second one"
                | "third one"
                | "last one"
                | "yes please"
                | "please do"
                | "lets do it"
                | "lets go"
                | "ship it"
                | "send it"
                | "merge it"
                | "run it"
                | "1"
                | "2"
                | "3"
                | "4"
                | "a"
                | "b"
                | "c"
                | "d"
                | "ja"
                | "jepp"
                | "jada"
                | "jo"
                | "nei"
                | "neida"
                | "takk"
                | "tusen takk"
                | "fint"
                | "supert"
                | "topp"
                | "greit"
                | "helt greit"
                | "okidoki"
                | "enig"
                | "bra"
                | "veldig bra"
                | "kjempebra"
                | "perfekt"
                | "kult"
                | "flott"
                | "herlig"
                | "hei"
                | "hallo"
                | "heisann"
                | "morn"
                | "god morgen"
                | "hæ"
                | "hae"
                | "hva"
                | "hvorfor"
                | "hvordan"
                | "begge"
                | "begge to"
                | "begge deler"
                | "alle"
                | "alle sammen"
                | "ingen"
                | "kjør"
                | "kjør på"
                | "kjor pa"
                | "fortsett"
                | "prøv igjen"
                | "prov igjen"
                | "vent"
                | "vent litt"
                | "glem det"
                | "stopp"
                | "den første"
                | "den andre"
                | "første"
                | "andre"
                | "ja takk"
                | "ja kjør på"
                | "ja gjør det"
                | "gjør det"
                | "gjor det"
                | "gjør begge"
                | "skjønner"
                | "forstår"
                | "stemmer"
                | "riktig"
                | "akkurat"
        )
    };
    is_exact_trivial(&joined) || is_exact_trivial(&no_apostrophe)
}

pub fn words_starts_with(words: &[String], prefix: &[&str]) -> bool {
    words.len() >= prefix.len()
        && words
            .iter()
            .zip(prefix.iter())
            .all(|(w, p)| w.as_str() == *p)
}

pub fn words_contains_phrase(words: &[String], phrase: &[&str]) -> bool {
    if phrase.is_empty() || words.len() < phrase.len() {
        return false;
    }
    words.windows(phrase.len()).any(|window| {
        window
            .iter()
            .zip(phrase.iter())
            .all(|(w, p)| w.as_str() == *p)
    })
}

pub fn is_discourse_filler(word: &str) -> bool {
    matches!(
        word,
        "so" | "but"
            | "and"
            | "well"
            | "ok"
            | "okay"
            | "wait"
            | "hey"
            | "hi"
            | "hmm"
            | "hm"
            | "um"
            | "uh"
            | "actually"
            | "basically"
            | "anyway"
            | "anyways"
            | "also"
            | "then"
            | "like"
            | "right"
            | "yeah"
            | "yes"
            | "no"
            | "alright"
            | "oh"
            | "ah"
            | "btw"
            | "men"
            | "så"
            | "altså"
            | "greit"
            | "nei"
            | "ja"
            | "vent"
            | "hei"
            | "også"
    )
}

pub fn strip_leading_discourse(words: &[String]) -> &[String] {
    let mut start = 0;
    while start < words.len() && is_discourse_filler(&words[start]) {
        start += 1;
    }
    &words[start..]
}

pub fn is_status_check_sentence(words: &[String], ends_with_question: bool) -> bool {
    if words.is_empty() || words.len() > 10 {
        return false;
    }
    let core = strip_leading_discourse(words);
    if core.is_empty() {
        return true;
    }
    if ends_with_question
        && core.len() <= 2
        && matches!(
            core[0].as_str(),
            "status"
                | "update"
                | "updates"
                | "working"
                | "live"
                | "fixed"
                | "done"
                | "ready"
                | "finished"
                | "ferdig"
                | "oppdatering"
        )
    {
        return true;
    }
    let joined = core.join(" ");
    let no_apos = joined.replace('\'', "");
    const STATUS_EXACT_OR_PREFIX: &[&str] = &[
        "status",
        "any update",
        "any updates",
        "any news",
        "any progress",
        "did that work",
        "did it work",
        "did that fix",
        "did it pass",
        "did it build",
        "did it finish",
        "did it deploy",
        "did you finish",
        "did it land",
        "did that land",
        "is it done",
        "is it live",
        "is that live",
        "is that done",
        "is it ready",
        "is it fixed",
        "is it working",
        "is it deployed",
        "is it merged",
        "is it running",
        "is it finished",
        "is that working",
        "is that fixed",
        "is that ready",
        "how is it going",
        "hows it going",
        "how did it go",
        "how did that go",
        "hows that going",
        "what is the status",
        "whats the status",
        "what happened",
        "whats happening",
        "whats the update",
        "where are we",
        "are you done",
        "are we done",
        "are you finished",
        "still working",
        "still running",
        "finished yet",
        "done yet",
        "live yet",
        "ready yet",
        "hvordan går det",
        "hvordan gar det",
        "er det ferdig",
        "er den ferdig",
        "er den live",
        "er det live",
        "funket det",
        "virket det",
        "gikk det",
        "noen oppdatering",
        "hva er status",
        "status på",
    ];
    STATUS_EXACT_OR_PREFIX.iter().any(|pat| {
        no_apos == *pat
            || no_apos
                .strip_prefix(pat)
                .is_some_and(|rest| rest.starts_with(' '))
    })
}

pub fn is_action_verb(word: &str) -> bool {
    matches!(
        word,
        // English engineering, product, workflow, deliverable, and standing-action verbs
        "fix"
            | "repair"
            | "patch"
            | "resolve"
            | "solve"
            | "debug"
            | "diagnose"
            | "troubleshoot"
            | "investigate"
            | "add"
            | "create"
            | "build"
            | "make"
            | "implement"
            | "introduce"
            | "wire"
            | "hook"
            | "integrate"
            | "embed"
            | "mount"
            | "expose"
            | "serve"
            | "update"
            | "upgrade"
            | "downgrade"
            | "change"
            | "modify"
            | "edit"
            | "adjust"
            | "tweak"
            | "tune"
            | "refine"
            | "improve"
            | "enhance"
            | "polish"
            | "optimize"
            | "speed"
            | "accelerate"
            | "raise"
            | "lower"
            | "tighten"
            | "loosen"
            | "strengthen"
            | "harden"
            | "simplify"
            | "streamline"
            | "clean"
            | "cleanup"
            | "tidy"
            | "prune"
            | "trim"
            | "strip"
            | "filter"
            | "gate"
            | "guard"
            | "enforce"
            | "require"
            | "validate"
            | "verify"
            | "audit"
            | "review"
            | "inspect"
            | "check"
            | "refactor"
            | "rewrite"
            | "rework"
            | "redesign"
            | "restructure"
            | "reorganize"
            | "migrate"
            | "port"
            | "convert"
            | "transform"
            | "extract"
            | "split"
            | "merge"
            | "consolidate"
            | "deduplicate"
            | "unify"
            | "align"
            | "sync"
            | "remove"
            | "delete"
            | "drop"
            | "kill"
            | "disable"
            | "enable"
            | "turn"
            | "switch"
            | "toggle"
            | "flip"
            | "swap"
            | "replace"
            | "hide"
            | "show"
            | "display"
            | "render"
            | "highlight"
            | "pin"
            | "unpin"
            | "mute"
            | "unmute"
            | "block"
            | "unblock"
            | "allow"
            | "deny"
            | "reject"
            | "dismiss"
            | "archive"
            | "restore"
            | "revert"
            | "rollback"
            | "undo"
            | "reset"
            | "restart"
            | "reboot"
            | "relaunch"
            | "rebuild"
            | "redeploy"
            | "reinstall"
            | "reconfigure"
            | "configure"
            | "setup"
            | "set"
            | "install"
            | "uninstall"
            | "provision"
            | "bootstrap"
            | "deploy"
            | "ship"
            | "release"
            | "publish"
            | "push"
            | "cut"
            | "bump"
            | "tag"
            | "package"
            | "bundle"
            | "sign"
            | "notarize"
            | "upload"
            | "download"
            | "fetch"
            | "pull"
            | "clone"
            | "fork"
            | "branch"
            | "commit"
            | "design"
            | "architect"
            | "plan"
            | "spec"
            | "draft"
            | "write"
            | "author"
            | "compose"
            | "generate"
            | "produce"
            | "compile"
            | "export"
            | "import"
            | "record"
            | "capture"
            | "log"
            | "track"
            | "monitor"
            | "watch"
            | "alert"
            | "notify"
            | "automate"
            | "schedule"
            | "trigger"
            | "run"
            | "execute"
            | "benchmark"
            | "profile"
            | "measure"
            | "test"
            | "reproduce"
            | "research"
            | "compare"
            | "evaluate"
            | "analyze"
            | "analyse"
            | "survey"
            | "find"
            | "locate"
            | "search"
            | "collect"
            | "gather"
            | "summarize"
            | "document"
            | "book"
            | "reserve"
            | "buy"
            | "purchase"
            | "order"
            | "pay"
            | "submit"
            | "file"
            | "register"
            | "apply"
            | "claim"
            | "cancel"
            | "refund"
            | "send"
            | "email"
            | "message"
            | "call"
            | "ring"
            | "invite"
            | "share"
            | "deliver"
            | "transfer"
            | "move"
            | "copy"
            | "rename"
            | "link"
            | "unlink"
            | "connect"
            | "disconnect"
            | "pair"
            | "unpair"
            | "attach"
            | "detach"
            | "open"
            | "close"
            | "start"
            | "stop"
            | "pause"
            | "work"
            | "focus"
            | "prioritize"
            | "triage"
            | "assign"
            | "delegate"
            | "escalate"
            | "keep"
            | "ensure"
            | "prevent"
            | "avoid"
            | "protect"
            | "secure"
            | "encrypt"
            | "rotate"
            | "revoke"
            | "grant"
            | "approve"
            // Norwegian action verbs (imperative and infinitive)
            | "fiks"
            | "fikse"
            | "reparer"
            | "reparere"
            | "løs"
            | "løse"
            | "feilsøk"
            | "undersøk"
            | "undersøke"
            | "sjekk"
            | "sjekke"
            | "verifiser"
            | "verifisere"
            | "teste"
            | "legg"
            | "legge"
            | "lag"
            | "lage"
            | "opprett"
            | "opprette"
            | "bygg"
            | "bygge"
            | "implementer"
            | "implementere"
            | "innfør"
            | "innføre"
            | "integrer"
            | "oppdater"
            | "oppdatere"
            | "oppgrader"
            | "endre"
            | "juster"
            | "forbedr"
            | "forbedre"
            | "hev"
            | "heve"
            | "stram"
            | "stramme"
            | "forenkle"
            | "rydd"
            | "rydde"
            | "rens"
            | "filtrer"
            | "håndhev"
            | "krev"
            | "refaktorer"
            | "skriv"
            | "skrive"
            | "designe"
            | "planlegg"
            | "migrer"
            | "konverter"
            | "flytt"
            | "flytte"
            | "bytt"
            | "bytte"
            | "erstatt"
            | "erstatte"
            | "splitt"
            | "fjern"
            | "fjerne"
            | "slett"
            | "slette"
            | "deaktiver"
            | "aktiver"
            | "skru"
            | "skjul"
            | "vis"
            | "arkiver"
            | "gjenopprett"
            | "tilbakestill"
            | "stopp"
            | "konfigurer"
            | "sett"
            | "sette"
            | "installer"
            | "avinstaller"
            | "publiser"
            | "sende"
            | "bestill"
            | "bestille"
            | "booke"
            | "kjøp"
            | "kjøpe"
            | "registrer"
            | "lever"
            | "levere"
            | "automatiser"
            | "overvåk"
            | "logg"
            | "fang"
            | "lagre"
            | "eksporter"
            | "importer"
            | "dokumenter"
            | "oppsummer"
            | "sammenlign"
            | "analyser"
            | "finn"
            | "finne"
            | "søk"
            | "hent"
            | "hente"
            | "husk"
            | "huske"
            | "sørg"
            | "sørge"
            | "unngå"
            | "sikre"
            | "beskytt"
            | "koble"
            | "par"
    )
}

pub fn is_anaphoric_or_filler_object(word: &str) -> bool {
    matches!(
        word,
        "it" | "that"
            | "this"
            | "them"
            | "both"
            | "all"
            | "one"
            | "now"
            | "again"
            | "here"
            | "there"
            | "going"
            | "on"
            | "sense"
            | "det"
            | "den"
            | "dem"
            | "begge"
            | "alle"
            | "nå"
            | "igjen"
    )
}

pub fn is_bare_pronoun_command(words: &[String]) -> bool {
    words.len() == 2 && is_anaphoric_or_filler_object(&words[1])
}

pub fn is_noun_subject_followup(word: &str) -> bool {
    matches!(
        word,
        "is" | "was"
            | "were"
            | "are"
            | "has"
            | "had"
            | "looks"
            | "seems"
            | "sounds"
            | "feels"
            | "worked"
            | "works"
            | "passed"
            | "succeeded"
            | "finished"
            | "completed"
            | "only"
            | "already"
            | "never"
            | "always"
            | "usually"
            | "sometimes"
            | "er"
            | "var"
            | "har"
            | "ser"
            | "virker"
            | "funker"
    )
}

pub fn clause_has_imperative_action(words: &[String]) -> bool {
    let mut slice = strip_leading_discourse(words);
    loop {
        if slice.is_empty() {
            return false;
        }
        if matches!(
            slice[0].as_str(),
            "please" | "pls" | "plz" | "just" | "first" | "next" | "finally" | "bare" | "først"
        ) {
            slice = &slice[1..];
            continue;
        }
        if words_starts_with(slice, &["go", "ahead", "and"]) {
            slice = &slice[3..];
            continue;
        }
        if words_starts_with(slice, &["let's"]) || words_starts_with(slice, &["lets"]) {
            slice = &slice[1..];
            continue;
        }
        if words_starts_with(slice, &["let", "us"]) || words_starts_with(slice, &["la", "oss"]) {
            slice = &slice[2..];
            continue;
        }
        break;
    }
    if slice.len() < 2 {
        return false;
    }
    let verb = slice[0].as_str();
    if !is_action_verb(verb) {
        return false;
    }
    if is_bare_pronoun_command(slice) || is_noun_subject_followup(&slice[1]) {
        return false;
    }
    // `open` is frequently an adjective ("open code", "open source"): require a determiner.
    if verb == "open"
        && !matches!(
            slice[1].as_str(),
            "a" | "an" | "the" | "my" | "our" | "this" | "that" | "new"
        )
    {
        return false;
    }
    if verb == "work" {
        return slice.len() >= 3 && slice[1] == "on";
    }
    if verb == "set" {
        return slice.len() >= 3 || slice[1] == "up";
    }
    if matches!(verb, "stop" | "make" | "check") {
        return slice.len() >= 3 && !(verb == "make" && slice[1] == "sense");
    }
    if verb == "keep" {
        return slice.len() >= 4;
    }
    true
}

pub fn is_polite_action_request(core: &[String]) -> Option<bool> {
    let prefix_len = if words_starts_with(core, &["can", "you"])
        || words_starts_with(core, &["can", "u"])
        || words_starts_with(core, &["could", "you"])
        || words_starts_with(core, &["could", "u"])
        || words_starts_with(core, &["would", "you"])
        || words_starts_with(core, &["would", "u"])
        || words_starts_with(core, &["will", "you"])
        || words_starts_with(core, &["will", "u"])
        || words_starts_with(core, &["can", "we"])
        || words_starts_with(core, &["could", "we"])
        || words_starts_with(core, &["kan", "du"])
        || words_starts_with(core, &["kunne", "du"])
        || words_starts_with(core, &["vil", "du"])
        || words_starts_with(core, &["gidder", "du"])
        || words_starts_with(core, &["kan", "vi"])
        || words_starts_with(core, &["kunne", "vi"])
    {
        2
    } else {
        return None;
    };

    let mut idx = prefix_len;
    let mut skipped = 0;
    while idx < core.len()
        && skipped < 4
        && matches!(
            core[idx].as_str(),
            "please"
                | "pls"
                | "plz"
                | "just"
                | "also"
                | "quickly"
                | "maybe"
                | "help"
                | "me"
                | "us"
                | "go"
                | "ahead"
                | "and"
                | "try"
                | "to"
                | "bare"
                | "også"
                | "gjerne"
                | "prøve"
                | "å"
        )
    {
        idx += 1;
        skipped += 1;
    }

    let after = &core[idx..];
    if after.len() >= 2 && is_action_verb(&after[0]) && !is_bare_pronoun_command(after) {
        if after[0] == "open"
            && !matches!(
                after[1].as_str(),
                "a" | "an" | "the" | "my" | "our" | "this" | "that" | "new"
            )
        {
            return Some(false);
        }
        return Some(true);
    }
    // "Can we get a ..." / "Kan vi få en ..." feature/deliverable requests
    if after.len() >= 3
        && matches!(after[0].as_str(), "get" | "have" | "få")
        && matches!(after[1].as_str(), "a" | "an" | "the" | "en" | "et")
    {
        return Some(true);
    }
    // Compound request where a second clause asks for a tangible deliverable ("... and produce a PDF report").
    for pos in idx..core.len() {
        if matches!(core[pos].as_str(), "and" | "og")
            && let Some(verb) = core.get(pos + 1)
            && matches!(
                verb.as_str(),
                "produce"
                    | "write"
                    | "create"
                    | "build"
                    | "fix"
                    | "add"
                    | "generate"
                    | "draft"
                    | "export"
                    | "send"
                    | "ship"
                    | "deploy"
                    | "lag"
                    | "skriv"
                    | "fiks"
                    | "bygg"
            )
            && core.len() >= pos + 3
        {
            return Some(true);
        }
    }
    Some(false)
}

pub fn is_feature_proposal_question(core: &[String]) -> bool {
    if words_starts_with(core, &["what", "if", "we"])
        && core.get(3).is_some_and(|w| {
            is_action_verb(w) || matches!(w.as_str(), "had" | "have" | "support" | "use")
        })
    {
        return true;
    }
    if words_starts_with(core, &["how", "about"])
        && core.get(2).is_some_and(|w| {
            matches!(
                w.as_str(),
                "adding"
                    | "building"
                    | "making"
                    | "creating"
                    | "having"
                    | "supporting"
                    | "showing"
                    | "moving"
                    | "a"
                    | "an"
            )
        })
    {
        return true;
    }
    words_starts_with(core, &["hva", "om", "vi"])
        && core.get(3).is_some_and(|w| {
            matches!(
                w.as_str(),
                "legger" | "lager" | "bygger" | "endrer" | "støtter" | "har"
            )
        })
}

pub fn starts_with_informational_opener(core: &[String]) -> bool {
    const INFO_PREFIXES: &[&[&str]] = &[
        &["what", "is"],
        &["what's"],
        &["whats"],
        &["what", "are"],
        &["what", "does"],
        &["what", "do"],
        &["what", "did"],
        &["what", "was"],
        &["what", "were"],
        &["what", "would"],
        &["how", "does"],
        &["how", "do"],
        &["how", "did"],
        &["how", "is"],
        &["how", "are"],
        &["how", "would"],
        &["why", "does"],
        &["why", "do"],
        &["why", "did"],
        &["why", "is"],
        &["why", "are"],
        &["why", "would"],
        &["are", "you", "saying"],
        &["do", "you", "mean"],
        &["so", "you", "mean"],
        &["tell", "me", "about"],
        &["tell", "me", "how"],
        &["tell", "me", "why"],
        &["tell", "me", "what"],
        &["explain"],
        &["help", "me", "understand"],
        &["hva", "er"],
        &["hva", "betyr"],
        &["hva", "mener"],
        &["hvordan", "fungerer"],
        &["hvordan", "virker"],
        &["hvorfor"],
        &["fortell", "meg"],
        &["forklar"],
        &["mener", "du"],
    ];
    INFO_PREFIXES
        .iter()
        .any(|prefix| words_starts_with(core, prefix))
}

pub fn is_conditional_prefix_before(words: &[String], start: usize) -> bool {
    if start == 0 {
        return false;
    }
    if matches!(
        words[start - 1].as_str(),
        "if" | "hvis"
            | "when"
            | "whenever"
            | "når"
            | "whether"
            | "unless"
            | "until"
            | "because"
            | "since"
            | "why"
    ) {
        return true;
    }
    start >= 2 && matches!(words[start - 2].as_str(), "if" | "hvis")
}

pub fn words_contains_non_conditional_phrase(words: &[String], phrase: &[&str]) -> bool {
    if phrase.is_empty() || words.len() < phrase.len() {
        return false;
    }
    words
        .windows(phrase.len())
        .enumerate()
        .any(|(idx, window)| {
            window
                .iter()
                .zip(phrase.iter())
                .all(|(w, p)| w.as_str() == *p)
                && !is_conditional_prefix_before(words, idx)
        })
}

pub fn is_explanatory_prose_sentence(words: &[String]) -> bool {
    if words.is_empty() {
        return false;
    }
    if matches!(
        words[0].as_str(),
        "well" | "because" | "since" | "aha" | "hmm" | "hm" | "right"
    ) {
        return true;
    }
    if words_starts_with(words, &["so", "you"])
        || words_starts_with(words, &["so", "it"])
        || words_starts_with(words, &["so", "basically"])
        || words_starts_with(words, &["then", "you"])
    {
        return true;
    }
    words_contains_phrase(words, &["thats", "why"])
        || words_contains_phrase(words, &["that's", "why"])
        || words_contains_phrase(words, &["that", "is", "why"])
        || words_contains_phrase(words, &["practical", "consequence"])
}

pub fn is_modal_action_verb(word: &str) -> bool {
    is_action_verb(word)
        || matches!(
            word,
            "support"
                | "handle"
                | "have"
                | "get"
                | "allow"
                | "let"
                | "give"
                | "stop"
                | "keep"
                | "ensure"
                | "prevent"
                | "avoid"
        )
}

pub fn words_contains_action_modal_to(words: &[String], phrase: &[&str]) -> bool {
    if phrase.is_empty() || words.len() <= phrase.len() {
        return false;
    }
    words
        .windows(phrase.len())
        .enumerate()
        .any(|(idx, window)| {
            if !window
                .iter()
                .zip(phrase.iter())
                .all(|(w, p)| w.as_str() == *p)
                || is_conditional_prefix_before(words, idx)
            {
                return false;
            }
            let mut next = idx + phrase.len();
            if words.get(next).is_some_and(|w| {
                matches!(
                    w.as_str(),
                    "not" | "also" | "first" | "quickly" | "really" | "actually" | "just"
                )
            }) {
                next += 1;
            }
            words.get(next).is_some_and(|w| is_modal_action_verb(w))
        })
}

pub fn has_modal_or_desire_directive(words: &[String], core: &[String]) -> bool {
    let is_hypothetical = matches!(
        core.first().map(String::as_str),
        Some("if" | "hvis" | "when" | "whenever" | "når")
    );
    if is_hypothetical {
        return false;
    }

    const EXPLICIT_DIRECTIVES: &[&[&str]] = &[
        &["i", "need", "you", "to"],
        &["i", "want", "you", "to"],
        &["want", "you", "to"],
        &["need", "you", "to"],
        &["i'd", "like", "you", "to"],
        &["id", "like", "you", "to"],
        &["i", "would", "like", "you", "to"],
        &["i'd", "like", "us", "to"],
        &["id", "like", "us", "to"],
        &["i", "would", "like", "us", "to"],
        &["i", "want", "it", "to"],
        &["i", "want", "us", "to"],
        &["i", "want", "a"],
        &["i", "want", "an"],
        &["i", "want", "the"],
        &["we", "want", "a"],
        &["we", "want", "the"],
        &["i'd", "like", "a"],
        &["id", "like", "a"],
        &["i", "would", "like", "a"],
        &["we", "need", "a"],
        &["i", "need", "a"],
        &["we", "need", "an"],
        &["i", "need", "an"],
        &["make", "sure"],
        &["be", "sure", "to"],
        &["don't", "forget", "to"],
        &["dont", "forget", "to"],
        &["remember", "to"],
        &["jeg", "vil", "ha"],
        &["jeg", "vil", "at"],
        &["jeg", "vil", "gjerne"],
        &["vi", "vil", "ha"],
        &["vi", "vil", "at"],
        &["vil", "at", "du"],
        &["sørg", "for"],
        &["husk", "å"],
        &["pass", "på", "at"],
    ];
    if EXPLICIT_DIRECTIVES
        .iter()
        .any(|phrase| words_contains_non_conditional_phrase(words, phrase))
    {
        return true;
    }

    if is_explanatory_prose_sentence(words) {
        return false;
    }

    const DESIRE_TO_DIRECTIVES: &[&[&str]] = &[
        &["i", "want", "to"],
        &["we", "want", "to"],
        &["i'd", "like", "to"],
        &["id", "like", "to"],
        &["i", "would", "like", "to"],
    ];
    if DESIRE_TO_DIRECTIVES
        .iter()
        .any(|phrase| words_contains_non_conditional_phrase(words, phrase))
    {
        return true;
    }

    const ACTION_TO_MODALS: &[&[&str]] = &[
        &["we", "need", "to"],
        &["i", "need", "to"],
        &["you", "need", "to"],
        &["we", "have", "to"],
        &["i", "have", "to"],
        &["you", "have", "to"],
        &["need", "to"],
        &["needs", "to"],
    ];
    if ACTION_TO_MODALS
        .iter()
        .any(|phrase| words_contains_action_modal_to(words, phrase))
    {
        return true;
    }

    const GENERAL_DIRECTIVES: &[&[&str]] = &[
        &["we", "should"],
        &["you", "should"],
        &["we", "must"],
        &["you", "must"],
        &["vi", "må"],
        &["jeg", "må"],
        &["du", "må"],
        &["vi", "trenger"],
        &["jeg", "trenger"],
        &["vi", "bør"],
        &["vi", "burde"],
        &["du", "bør"],
        &["need", "a"],
        &["need", "an"],
        &["it", "should"],
        &["this", "should"],
        &["that", "should"],
        &["should", "be", "able", "to"],
        &["should", "have"],
        &["should", "support"],
        &["should", "show"],
        &["should", "allow"],
        &["should", "reject"],
        &["should", "skip"],
        &["should", "strip"],
        &["should", "not"],
        &["shouldn't"],
        &["shouldnt"],
        &["should", "never"],
        &["should", "always"],
        &["must", "be"],
        &["must", "have"],
        &["must", "not"],
        &["must", "never"],
        &["must", "always"],
        &["må", "fikse"],
        &["må", "legge"],
        &["må", "bygge"],
        &["må", "lage"],
        &["må", "oppdatere"],
        &["må", "forbedre"],
        &["må", "endre"],
        &["må", "fjerne"],
        &["må", "støtte"],
        &["må", "ha"],
        &["må", "kunne"],
        &["må", "ikke"],
        &["må", "alltid"],
        &["må", "aldri"],
        &["trenger", "å"],
        &["trenger", "en"],
        &["trenger", "et"],
        &["det", "bør"],
        &["den", "bør"],
        &["burde", "ha"],
        &["bør", "ha"],
        &["bør", "støtte"],
        &["bør", "ikke"],
    ];
    GENERAL_DIRECTIVES
        .iter()
        .any(|phrase| words_contains_non_conditional_phrase(words, phrase))
}

pub fn has_feature_proposal_phrase(words: &[String]) -> bool {
    const PROPOSALS: &[&[&str]] = &[
        &["would", "be", "interesting", "to"],
        &["would", "be", "nice", "to"],
        &["would", "be", "great", "to"],
        &["would", "be", "cool", "to"],
        &["would", "be", "useful", "to"],
        &["would", "be", "awesome", "to"],
        &["would", "be", "helpful", "to"],
        &["would", "be", "better", "to"],
        &["would", "be", "interesting", "if"],
        &["would", "be", "nice", "if"],
        &["would", "be", "great", "if"],
        &["would", "be", "cool", "if"],
        &["would", "be", "useful", "if"],
        &["would", "be", "awesome", "if"],
        &["would", "be", "helpful", "if"],
        &["would", "be", "better", "if"],
        &["would", "love", "to", "have"],
        &["would", "love", "if"],
        &["would", "love", "a"],
        &["would", "love", "an"],
        &["hadde", "vært", "kult", "å"],
        &["hadde", "vært", "fint", "å"],
        &["hadde", "vært", "bra", "å"],
        &["hadde", "vært", "interessant", "å"],
        &["hadde", "vært", "nyttig", "å"],
        &["hadde", "vært", "kult", "med"],
        &["hadde", "vært", "fint", "med"],
        &["hadde", "vært", "bra", "med"],
    ];
    PROPOSALS
        .iter()
        .any(|phrase| words_contains_phrase(words, phrase))
}

pub fn has_standing_rule_signal(words: &[String], core: &[String]) -> bool {
    if core.len() >= 3
        && matches!(core[0].as_str(), "always" | "never" | "alltid" | "aldri")
        && is_action_verb(&core[1])
    {
        return true;
    }
    if core.len() >= 4
        && matches!(core[0].as_str(), "don't" | "dont" | "ikke")
        && is_action_verb(&core[1])
    {
        return true;
    }
    if core.len() >= 5 && words_starts_with(core, &["do", "not"]) && is_action_verb(&core[2]) {
        return true;
    }
    if core.len() >= 4 && core[0] == "stop" && core[1].ends_with("ing") {
        return true;
    }
    if core.len() >= 4 && words_starts_with(core, &["slutt", "å"]) {
        return true;
    }
    if words.len() >= 4 {
        const RULE_PHRASES: &[&[&str]] = &[
            &["from", "now", "on"],
            &["going", "forward"],
            &["standing", "rule"],
            &["new", "rule"],
            &["fra", "nå", "av"],
        ];
        if RULE_PHRASES
            .iter()
            .any(|phrase| words_contains_phrase(words, phrase))
        {
            return true;
        }
    }
    false
}

pub fn has_bug_report_signal(words: &[String], core: &[String]) -> bool {
    if matches!(core.first().map(String::as_str), Some("if" | "hvis")) {
        return false;
    }
    if words_contains_phrase(words, &["i", "don't", "think"])
        || words_contains_phrase(words, &["i", "dont", "think"])
    {
        return false;
    }
    const BUG_PHRASES: &[&[&str]] = &[
        &["crashes"],
        &["crashed"],
        &["crashing"],
        &["is", "broken"],
        &["are", "broken"],
        &["does", "nothing"],
        &["did", "nothing"],
        &["doesn't", "work"],
        &["doesnt", "work"],
        &["don't", "work"],
        &["dont", "work"],
        &["not", "working"],
        &["stopped", "working"],
        &["isn't", "working"],
        &["isnt", "working"],
        &["keeps", "crashing"],
        &["keeps", "failing"],
        &["keeps", "disconnecting"],
        &["keeps", "freezing"],
        &["freezes"],
        &["froze"],
        &["is", "frozen"],
        &["hangs"],
        &["is", "stuck"],
        &["stuck", "on"],
        &["blank", "screen"],
        &["white", "screen"],
        &["black", "screen"],
        &["fails", "to"],
        &["failing", "to"],
        &["throws", "an", "error"],
        &["401", "unauthorized"],
        &["500", "error"],
        &["502", "error"],
        &["503", "error"],
        &["krasjer"],
        &["kræsjer"],
        &["krasjet"],
        &["virker", "ikke"],
        &["funker", "ikke"],
        &["fungerer", "ikke"],
        &["gjør", "ingenting"],
        &["henger", "seg"],
        &["fryser"],
        &["er", "ødelagt"],
        &["sluttet", "å", "virke"],
        &["åpner", "ikke"],
        &["laster", "ikke"],
        &["kobler", "ikke", "til"],
        &["lukker", "ikke"],
    ];
    if BUG_PHRASES
        .iter()
        .any(|phrase| words_contains_phrase(words, phrase))
    {
        return true;
    }
    // Concrete app/system failure: "won't open", "can't close", "won't load", etc.
    for pair in words.windows(2) {
        if matches!(
            pair[0].as_str(),
            "won't" | "wont" | "can't" | "cant" | "cannot"
        ) && matches!(
            pair[1].as_str(),
            "open"
                | "close"
                | "load"
                | "start"
                | "stop"
                | "connect"
                | "save"
                | "send"
                | "play"
                | "sync"
                | "update"
                | "install"
                | "build"
                | "compile"
                | "run"
                | "render"
                | "scroll"
                | "refresh"
                | "dismiss"
                | "pair"
                | "login"
                | "sign"
                | "boot"
                | "respond"
                | "work"
                | "switch"
                | "navigate"
                | "tap"
                | "click"
        ) {
            return true;
        }
    }
    false
}

pub fn sentence_has_actionable_intent(sentence: &str, ends_with_question: bool) -> bool {
    let words = tokenize_words(sentence);
    if words.is_empty() || is_status_check_sentence(&words, ends_with_question) {
        return false;
    }
    let core = strip_leading_discourse(&words);
    if core.is_empty() {
        return false;
    }
    if let Some(is_action) = is_polite_action_request(core) {
        return is_action;
    }
    if is_feature_proposal_question(core) {
        return true;
    }
    if ends_with_question || starts_with_informational_opener(core) {
        return false;
    }
    if clause_has_imperative_action(&words)
        || has_modal_or_desire_directive(&words, core)
        || has_feature_proposal_phrase(&words)
        || has_standing_rule_signal(&words, core)
        || has_bug_report_signal(&words, core)
    {
        return true;
    }
    // Check comma-separated subclauses for imperative or standing-rule directives
    // (e.g. "First check the logs, then fix the timeout").
    if sentence.contains(',') {
        for sub in sentence.split(',') {
            let sub_words = tokenize_words(sub);
            if sub_words.is_empty() {
                continue;
            }
            let sub_core = strip_leading_discourse(&sub_words);
            if clause_has_imperative_action(&sub_words)
                || has_standing_rule_signal(&sub_words, sub_core)
            {
                return true;
            }
        }
    }
    false
}

pub fn has_explicit_agent_directive(words: &[String], cleaned: &str) -> bool {
    const DIRECT_PHRASES: &[&[&str]] = &[
        &["want", "you", "to"],
        &["need", "you", "to"],
        &["like", "you", "to"],
        &["can", "you"],
        &["can", "u"],
        &["could", "you"],
        &["could", "u"],
        &["would", "you"],
        &["will", "you"],
        &["kan", "du"],
        &["kunne", "du"],
        &["vil", "at", "du"],
        &["please"],
        &["pls"],
        &["plz"],
        &["make", "sure"],
        &["don't", "forget"],
        &["dont", "forget"],
        &["remember", "to"],
        &["remember", "till"],
        &["remember", "for", "later"],
        &["sørg", "for"],
        &["husk", "å"],
    ];
    if DIRECT_PHRASES
        .iter()
        .any(|phrase| words_contains_phrase(words, phrase))
    {
        return true;
    }
    if has_feature_proposal_phrase(words) {
        return true;
    }
    for (sentence, _) in split_sentences(cleaned) {
        let s_words = tokenize_words(&sentence);
        if s_words.is_empty() {
            continue;
        }
        let s_core = strip_leading_discourse(&s_words);
        if s_core.is_empty() {
            continue;
        }
        if is_polite_action_request(s_core) == Some(true)
            || has_standing_rule_signal(&s_words, s_core)
            || clause_has_imperative_action(&s_words)
        {
            return true;
        }
        if s_core.len() >= 3 && s_core[0] == "ask" {
            return true;
        }
    }
    false
}

pub fn is_reply_to_agent_question(cleaned: &str, last_agent_message_was_question: bool) -> bool {
    if !last_agent_message_was_question {
        return false;
    }
    let words = tokenize_words(cleaned);
    if words.is_empty() {
        return false;
    }
    if words.len() > 8 {
        let starts_like_conversational_answer = matches!(
            words[0].as_str(),
            "well"
                | "right"
                | "aha"
                | "hmm"
                | "hm"
                | "so"
                | "because"
                | "basically"
                | "actually"
                | "yes"
                | "yeah"
                | "yep"
                | "yup"
                | "no"
                | "nope"
                | "nah"
                | "ja"
                | "nei"
                | "fordi"
                | "altså"
                | "vel"
        ) || words_starts_with(&words, &["i", "think"])
            || words_starts_with(&words, &["i", "guess"])
            || words_starts_with(&words, &["i", "believe"])
            || words_starts_with(&words, &["i", "suppose"])
            || words_starts_with(&words, &["from", "what"])
            || words_starts_with(&words, &["the", "reason"])
            || words_starts_with(&words, &["jeg", "tror"])
            || words_starts_with(&words, &["jeg", "tenker"]);
        return starts_like_conversational_answer && !has_explicit_agent_directive(&words, cleaned);
    }
    let starts_like_answer = matches!(
        words[0].as_str(),
        "yes"
            | "yeah"
            | "yep"
            | "yup"
            | "sure"
            | "ok"
            | "okay"
            | "no"
            | "nope"
            | "nah"
            | "ja"
            | "nei"
            | "use"
            | "keep"
            | "pick"
            | "choose"
            | "go"
            | "do"
            | "try"
            | "just"
            | "only"
            | "either"
            | "both"
            | "neither"
            | "none"
            | "all"
            | "first"
            | "second"
            | "third"
            | "last"
            | "option"
            | "choice"
            | "alternativ"
            | "the"
            | "that"
            | "this"
            | "it"
            | "probably"
            | "maybe"
            | "actually"
            | "well"
            | "bruk"
            | "velg"
            | "ta"
            | "behold"
            | "den"
            | "det"
            | "kanskje"
    ) || words_starts_with(&words, &["i", "think"]);
    if starts_like_answer {
        return true;
    }
    // Allow a genuine fresh standalone directive (>= 4 words starting with a strong verb/directive)
    // even if the agent's previous reply ended with a question like "Anything else?".
    if words.len() < 4 {
        return true;
    }
    let has_strong_fresh_directive = matches!(
        words[0].as_str(),
        "fix"
            | "add"
            | "build"
            | "create"
            | "make"
            | "implement"
            | "refactor"
            | "remove"
            | "delete"
            | "update"
            | "deploy"
            | "ship"
            | "design"
            | "research"
            | "produce"
            | "raise"
            | "improve"
            | "investigate"
            | "book"
            | "submit"
            | "always"
            | "never"
            | "fiks"
            | "bygg"
            | "lag"
            | "opprett"
            | "fjern"
            | "slett"
            | "oppdater"
            | "forbedre"
    ) || words_starts_with(&words, &["we", "need", "to"])
        || words_starts_with(&words, &["i", "want", "you", "to"])
        || words_starts_with(&words, &["vi", "må"]);
    !has_strong_fresh_directive
}

/// Precision-first qualification gate for Host prompt-ingress intention capture.
///
/// Requires positive actionable intent (imperative/polite directive, modal commitment,
/// feature/design proposal, standing rule, or concrete bug report) and rejects pure Q&A,
/// conceptual discussion, status checks, and short answers to an agent's question.
pub fn qualifies_as_intention(text: &str, last_agent_message_was_question: bool) -> bool {
    let cleaned = strip_attachment_paths(text);
    if is_trivial_prompt(&cleaned) {
        return false;
    }
    if is_reply_to_agent_question(&cleaned, last_agent_message_was_question) {
        return false;
    }
    split_sentences(&cleaned)
        .into_iter()
        .any(|(sentence, is_question)| sentence_has_actionable_intent(&sentence, is_question))
}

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
