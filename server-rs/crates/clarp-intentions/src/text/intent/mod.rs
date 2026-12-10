mod signals;
pub use signals::*;

use super::lexicon::{
    is_action_verb, is_bare_pronoun_command, is_noun_subject_followup,
};
use super::trivial::{strip_leading_discourse, words_contains_phrase, words_starts_with};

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

