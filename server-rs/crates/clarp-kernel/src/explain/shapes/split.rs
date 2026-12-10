use serde_json::{Map, Value, json};

use crate::{python, tools};
use super::super::{
    HEREDOC, expanding, heredoc_consumer, lift_heredocs, strip_wrapper,
};
use super::*;

// ---- cutting a command into parts ----------------------------------------------------------

fn protect(sign: char) -> char {
    let found = PROTECTED.iter().find(|(plain, _)| *plain == sign);
    found.map_or(sign, |(_, written)| *written)
}

/// A word as it was, where a substitution in it was kept whole.
fn unprotect(word: &str) -> String {
    let back = |sign: char| {
        let found = PROTECTED.iter().find(|(_, written)| *written == sign);
        found.map_or(sign, |(plain, _)| *plain)
    };
    word.chars().map(back).collect()
}

/// A text as it was written: its redirections as `<` and `>` again, its substitutions too.
fn unmark(marked: &str) -> String {
    unprotect(&marked.replace(IN, "<").replace(OUT, ">"))
}

/// Where the `$(...)` that begins at `start` ends, when it only reads.
fn substitution_end(signs: &[char], start: usize) -> Option<usize> {
    let (mut quote, mut i) = (None::<char>, start + 2);
    loop {
        let sign = *signs.get(i)?;
        if let Some(open) = quote {
            if sign == open {
                quote = None;
            }
        } else if sign == '\'' || sign == '"' {
            quote = Some(sign);
        } else if sign == '(' {
            return None;
        } else if sign == ')' {
            break;
        }
        i += 1;
    }
    let inner: String = signs[start + 2..i].iter().collect();
    if python::strip(&inner).is_empty() || NOT_ONLY_READING.is_match(&inner) {
        return None;
    }
    for (index, segment) in inner.split('|').enumerate() {
        let words = tools::shell_split(segment)?;
        let base = words.first().map_or("", |word| last_part(word));
        let allowed = if index == 0 { SUBSTITUTE } else { FILTERS };
        let asks_git = index == 0
            && base == "git"
            && words
                .get(1)
                .is_some_and(|word| GIT_READ.contains(&word.as_str()));
        if !allowed.contains(&base) && !asks_git {
            return None;
        }
        let edits = base == "sed"
            && words
                .iter()
                .any(|word| word.starts_with("-i") || word == "--in-place");
        let sets = base == "date"
            && words
                .iter()
                .any(|word| word.starts_with("-s") || word.starts_with("--set"));
        if edits || sets {
            return None;
        }
    }
    Some(i + 1)
}

/// A command cut at the shell's operators outside of quotes: each part with the operator
/// before it and whether it redirects (its `<` and `>` are then written as [`IN`] and
/// [`OUT`]). `None`: it substitutes more than a reading, groups, or reads a heredoc, and is
/// told as one piece.
pub fn split_shell(command: &str) -> Option<Vec<(String, String, bool)>> {
    let signs: Vec<char> = command.chars().collect();
    let n = signs.len();
    let begins = |at: usize, with: &str| {
        let with: Vec<char> = with.chars().collect();
        n >= at + with.len() && signs[at..at + with.len()] == with[..]
    };
    let mut parts: Vec<(String, String, bool)> = Vec::new();
    let (mut current, mut quote, mut i) = (String::new(), None::<char>, 0);
    let (mut before, mut redirects) = (String::new(), false);
    while i < n {
        let sign = signs[i];
        if begins(i, "$(") && quote != Some('\'') {
            let end = substitution_end(&signs, i)?;
            current.extend(signs[i..end].iter().map(|sign| protect(*sign)));
            i = end;
            continue;
        }
        if let Some(open) = quote {
            if open == '"' && sign == '`' {
                return None;
            }
            current.push(sign);
            if sign == '\\' && open == '"' && i + 1 < n {
                current.push(signs[i + 1]);
                i += 1;
            } else if sign == open {
                quote = None;
            }
        } else if sign == '\'' || sign == '"' {
            quote = Some(sign);
            current.push(sign);
        } else if sign == '\\' && i + 1 < n {
            if signs[i + 1] == '\n' {
                // The line goes on.
                i += 2;
                continue;
            }
            current.push(sign);
            current.push(signs[i + 1]);
            i += 1;
        } else if matches!(sign, '`' | '(' | ')') || begins(i, "<<") {
            return None;
        } else if sign == '&'
            && ((i > 0 && matches!(signs[i - 1], '>' | '<')) || signs.get(i + 1) == Some(&'>'))
        {
            current.push(sign);
        } else if sign == '<' || sign == '>' {
            redirects = true;
            current.push(if sign == '<' { IN } else { OUT });
        } else if matches!(sign, '|' | '&' | ';' | '\n') {
            let two: String = signs[i..n.min(i + 2)].iter().collect();
            let operator = if ["&&", "||", "|&", ";;"].contains(&two.as_str()) {
                two
            } else {
                sign.to_string()
            };
            if operator == ";;" {
                return None;
            }
            i += operator.chars().count();
            let part = python::strip(&current).to_string();
            parts.push((part, std::mem::replace(&mut before, operator), redirects));
            redirects = false;
            current.clear();
            continue;
        } else {
            current.push(sign);
        }
        i += 1;
    }
    if quote.is_some() {
        return None;
    }
    parts.push((python::strip(&current).to_string(), before, redirects));
    parts.retain(|part| !part.0.is_empty());
    Some(parts)
}

/// A word of a part, or where it sends or takes what.
enum Shaped {
    Word(String),
    Redirect { operator: String, target: String },
}

/// The words of a part without the redirections that only drop or merge diagnostics; the
/// others as an operator and its target. Answers the words as the templates read them and
/// as the shape takes them. `None`: a redirection that cannot be read.
fn clean(words: &[String]) -> Option<(Vec<String>, Vec<Shaped>)> {
    let (mut plain, mut shaped, mut i) = (Vec::new(), Vec::new(), 0);
    while i < words.len() {
        let word = &words[i];
        i += 1;
        if DEVNULL.is_match(word) {
            continue;
        }
        let marked = word.contains(IN) || word.contains(OUT);
        let Some(found) = REDIRECT.captures(word).filter(|_| marked) else {
            if marked {
                return None;
            }
            plain.push(word.clone());
            shaped.push(Shaped::Word(word.clone()));
            continue;
        };
        let operator = unmark(&found[1]);
        let mut target = found[2].to_string();
        if target.is_empty() {
            target.clone_from(words.get(i)?);
            i += 1;
        }
        if target == "/dev/null" {
            continue;
        }
        if target.starts_with('&') || target.contains(IN) || target.contains(OUT) {
            return None;
        }
        plain.push(operator.clone());
        plain.push(target.clone());
        shaped.push(Shaped::Redirect { operator, target });
    }
    Some((plain, shaped))
}

/// A part's text as whoever explains it sees it: each heredoc written the one way, and
/// what it holds withheld.
fn withheld(lifted: &str) -> String {
    let count = lifted.matches(HEREDOC).count();
    let amid = format!(" {WITHHELD_HEREDOC} ");
    let written = HEREDOC_AMID.replace_all(lifted, NoExpand(&amid));
    format!("{}{}", python::strip(&written), WITHHELD_BODY.repeat(count))
}

/// A command with its heredocs lifted out, and with what they hold withheld, when every
/// heredoc can be shaped: the one simple command that reads it only runs it as a script or
/// stores it in a file, and what it holds runs nothing itself.
fn lift(command: &str) -> Option<(String, String)> {
    let lifted = lift_heredocs(command)?;
    if lifted.bodies.is_empty() {
        return Some((lifted.text, command.to_string()));
    }
    if lifted
        .bodies
        .iter()
        .any(|(body, quoted)| expanding(body, *quoted))
    {
        return None;
    }
    for (segment, _, redirects) in split_shell(&lifted.text)? {
        if !segment.contains(HEREDOC) {
            continue;
        }
        let words: Vec<String> = tools::shell_split(&segment)?
            .iter()
            .map(|word| unprotect(word))
            .collect();
        let words = if redirects { clean(&words)?.0 } else { words };
        if heredoc_consumer(&words).is_empty() {
            return None;
        }
    }
    Some((lifted.text, lifted.withheld))
}

/// A command with what each of its heredocs holds withheld, when every heredoc can be
/// shaped; otherwise the command as it is. What is withheld is never kept, sent or said, so
/// what is said of the call holds for whatever a heredoc held.
pub fn redact(command: &str) -> String {
    if !command.contains("<<") {
        return command.to_string();
    }
    let Some(inner) = strip_wrapper(command) else {
        return command.to_string();
    };
    match lift(&inner) {
        Some((_, hidden)) if hidden != inner => hidden,
        _ => command.to_string(),
    }
}

pub(super) fn bash(command: &str) -> Map<String, Value> {
    let mut activity = Map::new();
    activity.insert("name".to_string(), text("Bash"));
    activity.insert("command".to_string(), text(command));
    activity.insert("input".to_string(), json!({"command": command}));
    activity
}

/// What a part of a command was cut into: its text, the operator before it, its words as
/// the templates read them, and as the shape takes them.
struct Parsed {
    text: String,
    operator: String,
    plain: Vec<String>,
    shaped: Vec<Shaped>,
}

fn piped(operator: &str) -> bool {
    operator == "|" || operator == "|&"
}

pub(super) fn shell_parts(command: &str, depth: usize, key: &str) -> Vec<Part> {
    let Some(command) = strip_wrapper(command) else {
        let whole = first_program(command);
        return vec![exact(bash(command), command, "malformed", &whole, "?", key)];
    };
    let command = command.as_str();
    let whole = first_program(command);
    let as_one = |reason: &str| vec![exact(bash(command), command, reason, &whole, "?", key)];
    let Some(segments) = lift(command).and_then(|(lifted, _)| split_shell(&lifted)) else {
        return as_one("opaque");
    };
    let mut parsed: Vec<Parsed> = Vec::new();
    for (marked, operator, redirects) in segments {
        let Some(words) = tools::shell_split(&marked) else {
            return as_one("malformed");
        };
        let words: Vec<String> = words.iter().map(|word| unprotect(word)).collect();
        let cleaned = if redirects {
            clean(&words)
        } else {
            let shaped = words.iter().cloned().map(Shaped::Word).collect();
            Some((words, shaped))
        };
        let Some((plain, shaped)) = cleaned.filter(|(plain, _)| !plain.is_empty()) else {
            return as_one("opaque");
        };
        let first = plain.iter().find(|word| !ENV.is_match(word));
        let first = first.map_or("", String::as_str);
        if KEYWORDS.contains(&first) || KEYWORDS.contains(&plain[0].as_str()) {
            return as_one("opaque");
        }
        if piped(&operator) && !FILTERS.contains(&last_part(first)) {
            return as_one("opaque");
        }
        parsed.push(Parsed {
            text: unmark(&marked),
            operator,
            plain,
            shaped,
        });
    }
    if parsed.is_empty() {
        // A wordless inner script leaves the wrapper available for explanation.
        return if depth == 0 {
            as_one("opaque")
        } else {
            Vec::new()
        };
    }
    let mut parts: Vec<Part> = Vec::new();
    let mut cwd = String::new();
    for (index, part) in parsed.iter().enumerate() {
        let plain = &part.plain;
        let base = last_part(&plain[0]);
        if parsed.len() > 1 && base == "cd" && plain.len() <= 2 {
            cwd = plain.get(1).cloned().unwrap_or_default();
            continue;
        }
        if parsed.len() > 1 && NOOP.contains(&base) && plain.len() == 1 {
            continue;
        }
        if piped(&part.operator) && SHORTENED.is_match(&plain.join(" ")) {
            continue;
        }
        let into_another = parsed
            .get(index + 1)
            .is_some_and(|next| piped(&next.operator));
        let a_shell = ["bash", "sh", "zsh"].contains(&base);
        if depth < 2
            && !into_another
            && !piped(&part.operator)
            && plain.len() == 3
            && part.shaped.len() == 3
            && a_shell
            && (plain[1] == "-c" || plain[1] == "-lc")
        {
            // `bash -c '...'` runs what it is given: that is explained in its place.
            for mut inner in shell_parts(&plain[2], depth + 1, key) {
                if inner.cwd.is_empty() {
                    inner.cwd.clone_from(&cwd);
                }
                parts.push(inner);
            }
            continue;
        }
        parts.push(shell_part(&part.text, &part.shaped, &cwd, key));
    }
    if parts.is_empty() {
        // Every part was a `cd` or did nothing: the first is explained.
        return match parsed.first() {
            Some(first) => vec![shell_part(&first.text, &first.shaped, "", key)],
            None => as_one("opaque"),
        };
    }
    if parts.len() > MAX_PARTS {
        return as_one("too_many_parts");
    }
    parts
}

fn shell_part(marked: &str, shaped: &[Shaped], cwd: &str, key: &str) -> Part {
    let shown = if marked.contains(HEREDOC) {
        withheld(marked)
    } else {
        marked.to_string()
    };
    let activity = bash(&shown);
    let words: Vec<String> = shaped
        .iter()
        .filter_map(|entry| match entry {
            Shaped::Word(word) if word != HEREDOC => Some(word.clone()),
            _ => None,
        })
        .collect();
    let (runs, first) = program(&words);
    let mut shaper = match shape_words(&words) {
        Ok(shaper) => shaper,
        Err(reason) => {
            let mut part = exact(activity, &shown, reason, &runs, &first, key);
            part.cwd = cwd.to_string();
            return part;
        }
    };
    for entry in shaped {
        match entry {
            Shaped::Redirect { operator, target } => {
                shaper.slot("path", target, &format!("{operator} "));
            }
            // What a heredoc holds is no part of the shape, and no slot.
            Shaped::Word(word) if word == HEREDOC => shaper.literal("<<heredoc"),
            Shaped::Word(_) => {}
        }
    }
    let shape = identity(key, "shape", &json!(shaper.shape));
    let whole = identity(key, "exact", &text(&shown));
    let signature = format!("sh:{runs} #{shape}");
    let exact_key = format!("x:{runs} #{whole}");
    let legacy = if first == runs {
        Vec::new()
    } else {
        vec![
            (format!("sh:{first} #{shape}"), signature.clone()),
            (format!("x:{first} #{whole}"), exact_key.clone()),
        ]
    };
    Part {
        activity,
        signature,
        exact_key,
        program: runs,
        slots: shaper.slots,
        exact: false,
        reason: String::new(),
        cwd: cwd.to_string(),
        legacy,
    }
}

