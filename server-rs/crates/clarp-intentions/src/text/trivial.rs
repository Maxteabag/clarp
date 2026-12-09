use super::{is_short_choice_pattern, strip_attachment_paths, tokenize_words};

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

