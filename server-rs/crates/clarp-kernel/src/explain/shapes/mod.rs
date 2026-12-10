//! The parts of a tool's use, and the shape of each.
//!
//! What is said of one use is kept for the next use of the same shape. A shell command
//! is cut into its parts at the shell's operators (`&&`, `||`, `;`, `&`, `|`, a new line);
//! each part becomes a shape: its words, with every value that may differ between two
//! calls replaced by a slot of its kind (a number, a commit's name, an address, a path, a
//! variable, an identifier, free text, an assignment before the command). What stays as it
//! is, is what the call is: the program, plain lower-case words (they usually select what a
//! program does: `list` or `delete`), upper-case words, flags. A part's signature is its
//! program and the Host's own keyed hash of the shape, so that no word of a call is kept.
//!
//! Some forms are told through what they run: a heredoc by what reads it (its body is
//! withheld and is never a slot), `bash -c '...'` as the parts of its script, a
//! substitution that only reads (`$(date +%F)`) as one slot. A part that cannot be shaped
//! safely is exact: its signature is the hash of the whole part, and what was said of it
//! is said again only of the identical text. A `cd DIR` is no part: it is where the parts
//! after it run. A `| head -n N` at the end and `true` are left out.
//!
//! Nothing here runs a command. The rules are the Python Host's
//! (`server/lib/tool_explanation_shapes.py`), held by the `parts` and the `helpers` of
//! `tests/fixtures/tool-explanation-vectors.json`.

use crate::python::shell_quote;
use std::collections::BTreeMap;
use std::sync::LazyLock;

use regex::{NoExpand, Regex};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    BUILTINS, FILE_LIKE, FLAG, LABEL_CLIP, NAME, NUMBERED_PYTHON, SCRIPT, SHORTENED, WITHHELD_BODY,
    WITHHELD_HEREDOC, field, host_of, identity, last_part, lift_heredocs, pattern, peel, said_of,
    shell_label, text,
};
use crate::{python, tools};

/// A call of more parts than this is told as one.
pub const MAX_PARTS: usize = 8;
/// A shape longer than this, or with more than sixteen slots, is not kept as a shape.
const MAX_SHAPE: usize = 400;

/// What only filters or arranges what it is given: a command may be piped into these.
const FILTERS: &[&str] = &[
    "grep", "rg", "egrep", "fgrep", "head", "tail", "sort", "uniq", "wc", "cut", "tr", "jq",
    "column", "nl", "cat", "sed", "less", "more", "fmt", "fold", "rev", "tac",
];
const KEYWORDS: &[&str] = &[
    "{", "}", "(", ")", "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done",
    "case", "esac", "function", "select", "[[", "]]",
];
const NOOP: &[&str] = &["true", ":"];
/// The flags after which an interpreter is given its script as a word.
const INLINE: &[&str] = &["-c", "-e", "--eval", "-E", "-p", "--print", "-r"];
const SKIP_SEGMENT: &[&str] = &["for", "case", "select", "function"];
const LEADING: &[&str] = &[
    "do", "then", "else", "elif", "if", "while", "until", "!", "{", "(", "time", "exec", "nohup",
];
/// What a substitution may run and stay a plain value of the command around it: it only
/// reads, and prints something short.
const SUBSTITUTE: &[&str] = &[
    "date", "pwd", "whoami", "hostname", "id", "uname", "nproc", "basename", "dirname", "realpath",
    "readlink", "cat", "head", "tail", "ls", "wc", "echo", "printf", "seq", "which", "pgrep",
    "stat", "uuidgen", "jq", "grep", "rg", "sort", "cut", "tr", "ps", "tty",
];
const GIT_READ: &[&str] = &[
    "rev-parse",
    "describe",
    "merge-base",
    "rev-list",
    "symbolic-ref",
    "log",
    "show",
    "ls-files",
];
/// The fields of a named tool that are part of its shape.
const TOOL_FIELDS: &[&str] = &[
    "file_path",
    "path",
    "pattern",
    "query",
    "title",
    "summary",
    "description",
];
/// An unquoted `<` and `>`, as they are written before the words of a part are split, so
/// that a quoted `<b>` is never read as a redirection.
const IN: char = '\u{1}';
const OUT: char = '\u{2}';
/// A substitution that only reads is kept as one word while a part is split: its blanks,
/// quotes and backslashes are written as these until the word is read back.
const PROTECTED: [(char, char); 5] = [
    (' ', '\u{5}'),
    ('\t', '\u{6}'),
    ('\'', '\u{7}'),
    ('"', '\u{8}'),
    ('\\', '\u{e}'),
];

static PROGRAM: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9][A-Za-z0-9._+-]{0,60}$"));
static SAFE_PATH: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9._/~+-]{1,160}$"));
static WORD: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[a-z]+(?:[-_][a-z]+)*$"));
static VERSIONED: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[a-z]+\d{1,2}$"));
static UPPER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Z][A-Z_]*$"));
static NUMBER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[+-]?\d+(?:\.\d+)?[smhdkKMG%]?$"));
static URL: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z][A-Za-z0-9+.-]*://\S+$"));
static ID: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z0-9][A-Za-z0-9._:@+=,-]{0,160}$"));
static ENV: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?s)^([A-Za-z_][A-Za-z0-9_]*)=(.*)$"));
static MODULE: LazyLock<Regex> = LazyLock::new(|| pattern(r"^[A-Za-z_][A-Za-z0-9_.]{0,80}$"));
static SHORT_WITH_NUMBER: LazyLock<Regex> = LazyLock::new(|| pattern(r"^(-[A-Za-z])(\d+)$"));
static LONG_WITH_VALUE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?s)^(--[a-z][a-z0-9-]{1,30})=(.*)$"));
static DEVNULL: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^(?:[12&]?\x02\x02?|\x02&)/dev/null$|^2\x02&1$|^\x02&2$|^1\x02&2$"));
static REDIRECT: LazyLock<Regex> = LazyLock::new(|| pattern(r"(?s)^([12&]?\x02\x02?|\x01)(.*)$"));
static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"\{([a-z]+[0-9]+(?:_name|_host)?)\}"));
static NUMBER_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    pattern(concat!(
        r"(?i)\b(?:zero|one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|",
        r"fifteen|twenty|thirty|fifty|hundred|thousand|dozen|single|double|twice|once)\b",
    ))
});
static DIGIT: LazyLock<Regex> = LazyLock::new(|| pattern(r"\d"));
static WRAPPER_START: LazyLock<Regex> =
    LazyLock::new(|| pattern("^\\s*(?:/\\S*/)?(?:ba|z)?sh\\s+-l?c\\s+['\"]?"));
static OPERATORS: LazyLock<Regex> = LazyLock::new(|| pattern(r"&&|\|\||[;\n|&]"));
static NOT_ONLY_READING: LazyLock<Regex> = LazyLock::new(|| pattern("[`$<>;&\\n\\\\]"));
static HEREDOC_AMID: LazyLock<Regex> = LazyLock::new(|| pattern(r"\s*\x03\s*"));

/// One piece of a tool's use that is explained by itself.
#[derive(Clone, Debug, PartialEq)]
pub struct Part {
    /// What is shown of this part to whoever explains it.
    pub activity: Map<String, Value>,
    /// What an explanation of its shape is kept under.
    pub signature: String,
    /// What an explanation of exactly this text is kept under; the signature itself where
    /// the part is exact.
    pub exact_key: String,
    /// The program it runs, or the tool it is.
    pub program: String,
    /// The values of this call, by the name of their slot.
    pub slots: Map<String, Value>,
    /// Whether it could not be shaped, and is known by its whole text only.
    pub exact: bool,
    /// Why it is exact.
    pub reason: String,
    /// The directory it runs in, where a `cd` before it said so.
    pub cwd: String,
    /// Names an earlier version kept this part under, each with the name it has now, so
    /// that what was learned then is still found, and moved.
    pub legacy: Vec<(String, String)>,
}

impl Part {
    /// The part as it is written down and sent.
    pub fn to_json(&self) -> Value {
        let legacy: Vec<Value> = self
            .legacy
            .iter()
            .map(|(old, new)| json!([old, new]))
            .collect();
        json!({
            "activity": self.activity, "signature": self.signature, "exact_key": self.exact_key,
            "program": self.program, "slots": self.slots, "exact": self.exact,
            "reason": self.reason, "cwd": self.cwd, "legacy": legacy,
        })
    }

    /// A part read back from what [`Part::to_json`] wrote. What is not there is empty.
    pub fn from_json(value: &Value) -> Self {
        let said = |key: &str| value[key].as_str().unwrap_or_default().to_string();
        let pairs = value["legacy"].as_array().into_iter().flatten();
        Self {
            activity: value["activity"].as_object().cloned().unwrap_or_default(),
            signature: said("signature"),
            exact_key: said("exact_key"),
            program: said("program"),
            slots: value["slots"].as_object().cloned().unwrap_or_default(),
            exact: value["exact"].as_bool().unwrap_or(false),
            reason: said("reason"),
            cwd: said("cwd"),
            legacy: pairs
                .map(|pair| {
                    let at = |index: usize| pair[index].as_str().unwrap_or_default().to_string();
                    (at(0), at(1))
                })
                .collect(),
        }
    }

    /// The part as the templates are asked about it: with the directory it runs in.
    pub fn template_activity(&self) -> Map<String, Value> {
        let mut activity = self.activity.clone();
        if !self.cwd.is_empty() && activity.get("name").and_then(Value::as_str) == Some("Bash") {
            let kind = activity
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let own = shell_command(&activity, python::strip(kind));
            let command = if starts_in(own, &self.cwd) {
                own.to_owned()
            } else {
                format!("cd {} && {own}", shell_quote(&self.cwd))
            };
            activity.insert("command".to_string(), text(&command));
            activity.insert("input".to_string(), json!({"command": command}));
        }
        activity
    }
}

/// Read the leading directory change without parsing the command that follows it.
fn starts_in(command: &str, cwd: &str) -> bool {
    let punctuation = |sign: char| "();<>|&".contains(sign);
    let mut signs = command.chars().peekable();
    let mut prefix = String::new();
    let mut quote = None;

    while let Some(sign) = signs.next() {
        match (quote, sign) {
            (open, '\\') if open != Some('\'') => {
                let Some(escaped) = signs.next() else {
                    return false;
                };
                prefix.push(sign);
                prefix.push(escaped);
            }
            (Some(open), close) if open == close => {
                quote = None;
                prefix.push(close);
            }
            (None, '\'' | '"') => {
                quote = Some(sign);
                prefix.push(sign);
            }
            (None, '#') => {
                while signs.next_if(|&next| next != '\n').is_some() {}
                prefix.push(' ');
            }
            (None, sign) if punctuation(sign) => {
                let separator = sign == ';' || (sign == '&' && signs.next_if_eq(&'&').is_some());
                return separator
                    && !signs.peek().is_some_and(|&next| punctuation(next))
                    && tools::shell_split(&prefix).is_some_and(|words| words == ["cd", cwd]);
            }
            _ => prefix.push(sign),
        }
    }
    false
}

/// A part known by its whole text. `previous`: the program an earlier version named it by.
fn exact(
    activity: Map<String, Value>,
    whole: &str,
    reason: &str,
    program: &str,
    previous: &str,
    key: &str,
) -> Part {
    let digest = identity(key, "exact", &text(whole));
    let or_unknown = |name: &str| {
        if name.is_empty() {
            "?".to_string()
        } else {
            name.to_string()
        }
    };
    let signature = format!("x:{} #{digest}", or_unknown(program));
    let old = format!("x:{} #{digest}", or_unknown(previous));
    let legacy = if old == signature {
        Vec::new()
    } else {
        vec![(old, signature.clone())]
    };
    Part {
        activity,
        exact_key: signature.clone(),
        signature,
        program: program.to_string(),
        slots: Map::new(),
        exact: true,
        reason: reason.to_string(),
        cwd: String::new(),
        legacy,
    }
}

/// The program a simple command runs, looking through what only changes how it runs, and
/// the name of its first word: each as a name, or `?`.
fn program(words: &[String]) -> (String, String) {
    let words: Vec<String> = words
        .iter()
        .filter(|word| !ENV.is_match(word))
        .cloned()
        .collect();
    let first = words.first().map_or("?", |word| last_part(word));
    let rest = &words[peel(&words, true)..];
    let runs = rest.first().map_or(first, |word| last_part(word));
    let named = |name: &str| {
        if NAME.is_match(name) {
            name.to_string()
        } else {
            "?".to_string()
        }
    };
    (named(runs), named(first))
}

/// The program a whole command mostly runs, where the command is told as one piece: of its
/// first simple command, with a `cd` before it, assignments, the shell's own words and what
/// does nothing passed over. A program's name only, never what it is given.
pub fn first_program(command: &str) -> String {
    let unwrapped = WRAPPER_START.replace(command, "");
    // What a heredoc holds is never read as commands.
    let read = match lift_heredocs(&unwrapped) {
        Some(lifted) => lifted.text,
        None => unwrapped.into_owned(),
    };
    for segment in OPERATORS.split(&read) {
        let words: Vec<&str> = segment
            .split(python::blank)
            .filter(|word| !word.is_empty())
            .collect();
        let mut from = 0;
        let mut assigned_by_running = false;
        while let Some(word) = words.get(from) {
            let assignment = ENV.is_match(word);
            if !LEADING.contains(word) && !assignment {
                break;
            }
            if assignment && (word.contains("$(") || word.contains('`')) {
                // What is being assigned is not what the command runs.
                assigned_by_running = true;
                break;
            }
            from += 1;
        }
        let left = if assigned_by_running {
            String::new()
        } else {
            words[from..].join(" ")
        };
        // `(cd x && make)`, `$(git ...)`: the program inside the punctuation.
        let words: Vec<String> = left
            .replace("$(", " ")
            .split(python::blank)
            .map(|word| {
                let word = word.trim_start_matches(['(', '{', '!']);
                word.trim_end_matches([')', '}']).trim_matches(['\'', '"'])
            })
            .filter(|word| !word.is_empty() && !LEADING.contains(word))
            .map(str::to_string)
            .collect();
        let Some(first) = words.first() else {
            continue;
        };
        if SKIP_SEGMENT.contains(&first.as_str()) {
            continue;
        }
        let name = program(&words).0;
        let own = [BUILTINS.as_slice(), NOOP, KEYWORDS].concat();
        if name.is_empty() || own.contains(&name.as_str()) || !PROGRAM.is_match(&name) {
            continue;
        }
        return name;
    }
    String::new()
}

// ---- the kind of a word --------------------------------------------------------------------

/// Whether a word could be a commit's name: seven to sixty-four hex signs, a digit and a
/// letter among them.
fn commit_like(word: &str) -> bool {
    let letter = |sign: u8| (b'a'..=b'f').contains(&sign);
    (7..=64).contains(&word.len())
        && word
            .bytes()
            .all(|sign| sign.is_ascii_digit() || letter(sign))
        && word.bytes().any(|sign| sign.is_ascii_digit())
        && word.bytes().any(letter)
}

/// The kind of slot a word is a value of, or `None` where it stays as it is.
pub fn kind(word: &str) -> Option<&'static str> {
    if commit_like(word) {
        return Some("sha");
    }
    if WORD.is_match(word) || VERSIONED.is_match(word) || UPPER.is_match(word) {
        return None;
    }
    if NUMBER.is_match(word) {
        return Some("num");
    }
    if URL.is_match(word) {
        return Some("url");
    }
    if word.contains('$') {
        return Some("expr");
    }
    // A word of nothing begins with whatever is asked, as Python has it.
    let begins = word.is_empty() || word.starts_with(['.', '~']);
    let path_like = word.contains('/') || begins || FILE_LIKE.is_match(word);
    if !word.chars().any(python::blank) && path_like {
        return Some("path");
    }
    if ID.is_match(word) {
        return Some("id");
    }
    Some("text")
}

/// A shape as it grows: the words that stay, the slots in their places, and what this
/// call has in each slot.
#[derive(Default)]
struct Shaper {
    shape: Vec<String>,
    slots: Map<String, Value>,
    counts: BTreeMap<&'static str, usize>,
}

impl Shaper {
    fn literal(&mut self, word: &str) {
        self.shape.push(word.to_string());
    }

    fn slot(&mut self, kind: &'static str, value: &str, prefix: &str) {
        let count = self.counts.entry(kind).or_insert(0);
        *count += 1;
        self.slots.insert(format!("{kind}{count}"), text(value));
        self.shape.push(format!("{prefix}{{{kind}}}"));
    }

    fn word(&mut self, word: &str, prefix: &str) {
        match kind(word) {
            None => self.literal(&format!("{prefix}{word}")),
            Some(kind) => self.slot(kind, word, prefix),
        }
    }
}

fn interpreter(word: &str) -> bool {
    let base = last_part(word);
    SCRIPT.contains(&base) || NUMBERED_PYTHON.is_match(base)
}

/// The shape of one simple command, or why it has to stay exact.
fn shape_words(words: &[String]) -> Result<Shaper, &'static str> {
    let mut shaper = Shaper::default();
    let (wrappers, words) = words.split_at(peel(words, true));
    for word in wrappers {
        if let Some(found) = ENV.captures(word) {
            shaper.slot("env", &found[2], &format!("{}=", &found[1]));
        } else if word.starts_with('-') && !NUMBER.is_match(word) {
            if !FLAG.is_match(word) {
                return Err("unsafe_flag");
            }
            shaper.literal(word);
        } else {
            shaper.word(word, "");
        }
    }
    let Some((program, rest)) = words.split_first() else {
        return Err("malformed");
    };
    let safe = if program.contains('/') {
        &SAFE_PATH
    } else {
        &PROGRAM
    };
    if !safe.is_match(program) {
        return Err("unsafe_program");
    }
    shaper.literal(program);
    let mut interprets = interpreter(program);
    let mut script_named = false;
    let mut i = 0;
    while i < rest.len() {
        let word = rest[i].as_str();
        if word.starts_with('-') && word != "-" && !NUMBER.is_match(word) {
            if interprets && !script_named && INLINE.contains(&word) {
                return Err("inline_code");
            }
            if let (true, Some(module)) =
                (interprets && !script_named && word == "-m", rest.get(i + 1))
            {
                if !MODULE.is_match(module) {
                    return Err("unsafe_program");
                }
                shaper.literal(word);
                shaper.literal(module);
                script_named = true;
                i += 2;
                continue;
            }
            if let Some(found) = LONG_WITH_VALUE.captures(word) {
                shaper.word(&found[2], &format!("{}=", &found[1]));
            } else if let Some(found) = SHORT_WITH_NUMBER.captures(word) {
                shaper.literal(&found[1]);
                shaper.slot("num", &found[2], "");
            } else if FLAG.is_match(word) || word == "--" {
                shaper.literal(word);
            } else {
                return Err("unsafe_flag");
            }
        } else if interprets && !script_named {
            // The script an interpreter runs is what the call does, not a value of it.
            if !SAFE_PATH.is_match(word) {
                return Err("unsafe_program");
            }
            shaper.literal(word);
            script_named = true;
        } else if word.chars().count() > 240 {
            return Err("long_value");
        } else if interpreter(word) && kind(word).is_none() {
            // `uv run python x.py`: the script after an interpreter that is run by another
            // program is what the call does too.
            shaper.literal(word);
            interprets = true;
            script_named = false;
        } else {
            shaper.word(word, "");
        }
        i += 1;
    }
    if shaper.shape.join(" ").chars().count() > MAX_SHAPE || shaper.slots.len() > 16 {
        return Err("long_shape");
    }
    Ok(shaper)
}

mod split;
pub use split::{redact, split_shell};
use split::shell_parts;
#[cfg(test)]
use split::bash;

mod templates;
use templates::shell_command;
pub(super) use templates::foreign;
pub use templates::{join, lacks_command, parameterise, placeholders, render, slot_values, split, with_scripts};

#[cfg(test)]
mod tests;
