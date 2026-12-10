use super::super::lexicon::is_action_verb;
use super::super::trivial::{
    is_status_check_sentence, is_trivial_prompt, strip_leading_discourse, words_contains_phrase,
    words_starts_with,
};
use super::super::{split_sentences, strip_attachment_paths, tokenize_words};
use super::*;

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
