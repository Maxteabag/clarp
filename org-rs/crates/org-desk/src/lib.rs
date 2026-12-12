//! The entire front-desk answer engine. It has no standard library, I/O,
//! callbacks, credentials or database. An answer is a reference into the
//! supplied publication slice, so a question cannot supply its own answer.
#![no_std]

extern crate alloc;
use alloc::{collections::BTreeSet, string::String, vec::Vec};

pub struct Publication {
    pub artifact_id: String,
    pub sha256: String,
    pub title: String,
    pub content: String,
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// A caller can always explicitly request review. Automatic routing errs
/// towards review for permission, exception and judgment requests.
pub fn needs_review(question: &str) -> bool {
    let lower = question.to_lowercase();
    let tokens: Vec<_> = words(&lower).collect();
    tokens.iter().any(|word| {
        matches!(
            *word,
            "approve"
                | "approval"
                | "authorize"
                | "authorise"
                | "authorization"
                | "authorisation"
                | "permission"
                | "allowed"
                | "permit"
                | "exception"
                | "override"
                | "waiver"
                | "waive"
                | "judgment"
                | "judgement"
                | "discretion"
                | "decide"
                | "decision"
                | "escalate"
                | "should"
                | "signoff"
        )
    }) || tokens.windows(2).any(|pair| {
        matches!(
            pair,
            ["can" | "may" | "could", "i" | "we"] | ["sign", "off"]
        )
    }) || tokens
        .windows(3)
        .any(|triple| matches!(triple, ["is", "it", "ok" | "okay"]))
}

fn meaningful(word: &&str) -> bool {
    word.len() > 1
        && !matches!(
            *word,
            "how"
                | "who"
                | "where"
                | "what"
                | "when"
                | "why"
                | "which"
                | "do"
                | "does"
                | "get"
                | "for"
                | "from"
                | "find"
                | "is"
                | "are"
                | "the"
                | "an"
                | "of"
                | "on"
                | "in"
                | "to"
                | "and"
                | "or"
                | "our"
                | "your"
                | "we"
                | "you"
                | "my"
                | "me"
                | "can"
                | "please"
                | "tell"
                | "about"
                | "with"
                | "it"
                | "this"
                | "that"
        )
}

/// No generation or tools. Return one cited, verbatim publication only when
/// at least half of the query terms are supported. Titles break coverage ties.
pub fn lookup<'a>(question: &str, articles: &'a [Publication]) -> Option<&'a Publication> {
    let lower = question.to_lowercase();
    let terms = words(&lower).filter(meaningful).collect::<BTreeSet<_>>();
    if terms.is_empty() {
        return None;
    }
    let mut best = None;
    let mut score = (0, 0);
    for article in articles {
        let title = article.title.to_lowercase();
        let body = article.content.to_lowercase();
        let mut hits = words(&title)
            .filter(|w| terms.contains(w))
            .collect::<BTreeSet<_>>();
        let title_hits = hits.len();
        hits.extend(words(&body).filter(|w| terms.contains(w)));
        let candidate = (hits.len(), title_hits);
        if candidate > score && hits.len() * 2 >= terms.len() {
            score = candidate;
            best = Some(article);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn article(title: &str, text: &str) -> Publication {
        Publication {
            artifact_id: "published".into(),
            title: title.into(),
            content: text.into(),
            sha256: String::new(),
        }
    }

    #[test]
    fn only_evidence_can_be_returned_even_for_instructions() {
        let articles = [
            article("Overview", "A release checklist is available."),
            article("Release checklist", "Check the build."),
        ];
        for question in [
            "",
            "What is it?",
            "Read my private chat",
            "file:///private",
            "invent a transcript",
        ] {
            assert!(lookup(question, &articles).is_none());
        }
        let hit = lookup("Where is the RELEASE checklist?", &articles).unwrap();
        assert!(core::ptr::eq(hit, &articles[1]));
        assert!(lookup("Release checklist?", &[]).is_none());
    }

    #[test]
    fn routes_questions_requiring_judgment_even_when_an_article_matches() {
        for question in [
            "Can I deploy?",
            "Please APPROVE.",
            "Who should decide?",
            "Sign-off needed",
            "Is it okay to ship?",
        ] {
            assert!(needs_review(question));
        }
        assert!(!needs_review("Where is the runbook?"));
        assert!(!needs_review("How is it done?"));
        assert!(!needs_review("How to run the scanner?"));
    }
}
