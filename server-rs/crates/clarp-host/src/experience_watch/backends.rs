//! Whether each backend's turns on this Host reach the chat: `backend_failures`.
//!
//! Pure folding, failure windowing, and summary formatting live in
//! [`clarp_experience::backends`]; this adapter translates `clarp_kernel` turn outcomes and
//! formats local clock timestamps.

use std::collections::BTreeSet;

pub(crate) use clarp_experience::{Ended, How};
use clarp_experience::{evaluate_backend_findings, fold_ended_turns, short_reason};
use clarp_kernel::conversation::Entry;
use clarp_kernel::failures::{AUTH, ENDED_FROM_OUTSIDE, FOLDER_MISSING, INTERRUPTED, USAGE_LIMIT};
use clarp_kernel::turn::{COMPACTION, Origin, Outcome};
use jiff::tz::TimeZone;

use super::book::Seen;

/// The finding's kind; its subject is the backend.
pub(super) const KIND: &str = clarp_experience::BACKEND_FAILURES_KIND;

/// Whether any of these rows is a reply with words, or a note, of this turn: in any audience,
/// so a coordination reply hidden from the user's view counts.
pub(crate) fn said<'a>(rows: impl IntoIterator<Item = &'a Entry>, turn: u64) -> bool {
    rows.into_iter().any(|entry| match entry {
        Entry::Reply(reply) => reply.turn == turn && !reply.text.trim().is_empty(),
        Entry::Note(note) => note.turn == turn,
        _ => false,
    })
}

/// How a settled turn counts for backend health monitoring.
pub(crate) fn judged(
    outcome: &Outcome,
    origin: &Origin,
    answered: bool,
    owners_word: bool,
) -> Option<How> {
    match outcome {
        Outcome::Completed
            if answered || matches!(origin, Origin::Trigger { name } if name == COMPACTION) =>
        {
            Some(How::Answered)
        }
        Outcome::Completed if !owners_word && matches!(origin, Origin::Agent { .. }) => {
            Some(How::Silent)
        }
        Outcome::Completed => Some(How::Empty),
        Outcome::Failed { kind, .. }
            if kind == USAGE_LIMIT
                || kind == INTERRUPTED
                || kind == FOLDER_MISSING
                || kind == ENDED_FROM_OUTSIDE =>
        {
            None
        }
        Outcome::Failed { kind, .. } if kind == AUTH => Some(How::SignIn),
        Outcome::Failed { reason, kind } => Some(How::Failed {
            reason: short_reason(reason, kind),
        }),
        Outcome::Stopped { .. }
        | Outcome::Interrupted { .. }
        | Outcome::Replaced { .. }
        | Outcome::Withdrawn { .. } => None,
    }
}

/// Takes the newly told ends into what the book keeps: each turn once, the last two hours.
pub(super) fn fold(kept: &mut Vec<Ended>, told: Vec<Ended>, now: i64) {
    fold_ended_turns(kept, told, now);
}

/// Evaluates `backend_failures` findings over the last hour.
pub(super) fn findings(
    seen: &mut Seen,
    kept: &[Ended],
    open: &BTreeSet<String>,
    host: &str,
    zone: &TimeZone,
    now: i64,
) {
    evaluate_backend_findings(seen, kept, open, host, now, |ms| {
        jiff::Timestamp::from_millisecond(ms)
            .map(|at| at.to_zoned(zone.clone()).strftime("%H:%M").to_string())
            .unwrap_or_default()
    });
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::book::{Book, BookExt as _, Notice};
    use super::super::settings::Settings;
    use super::*;
    use crate::fleet::Directory;

    const START: i64 = 1_800_000_000_000;
    const MINUTE: i64 = 60_000;

    fn failed(reason: &str, kind: &str) -> Outcome {
        Outcome::Failed {
            reason: reason.into(),
            kind: kind.into(),
        }
    }

    fn ended(turn: u64, at: i64, how: How) -> Ended {
        Ended {
            agent_id: format!("agent-{turn}"),
            session: format!("kai-{turn}"),
            backend: "deepseek".into(),
            turn,
            at,
            how,
        }
    }

    fn crash(reason: &str) -> How {
        How::Failed {
            reason: reason.into(),
        }
    }

    fn seen(kept: &[Ended], open: &[&str], now: i64) -> BTreeMap<(String, String), String> {
        let mut seen = Seen::default();
        let open = open.iter().map(|s| (*s).to_owned()).collect();
        findings(&mut seen, kept, &open, "host-test", &TimeZone::UTC, now);
        seen.found
    }

    #[test]
    fn a_turn_counts_when_it_failed_said_nothing_or_failed_to_sign_in_and_not_for_a_stop_or_a_limit()
     {
        let user = Origin::User;
        assert_eq!(
            judged(&Outcome::Completed, &user, true, false),
            Some(How::Answered)
        );
        assert_eq!(
            judged(&Outcome::Completed, &user, false, false),
            Some(How::Empty)
        );
        let compaction = Origin::Trigger {
            name: COMPACTION.into(),
        };
        assert_eq!(
            judged(&Outcome::Completed, &compaction, false, false),
            Some(How::Answered)
        );
        let agent = Origin::Agent {
            agent_id: "front-desk".into(),
        };
        assert_eq!(
            judged(&Outcome::Completed, &agent, false, false),
            Some(How::Silent)
        );
        assert_eq!(
            judged(&Outcome::Completed, &agent, true, false),
            Some(How::Answered)
        );
        assert_eq!(
            judged(&Outcome::Completed, &agent, false, true),
            Some(How::Empty)
        );
        assert_eq!(
            judged(&failed("process exited 1\nmore", "runner_exit"), &user, false, false),
            Some(crash("process exited 1"))
        );
        assert_eq!(
            judged(&failed("", ""), &user, false, false),
            Some(crash("unknown"))
        );
        assert_eq!(
            judged(&failed("Not logged in", AUTH), &user, false, false),
            Some(How::SignIn)
        );
        assert_eq!(
            judged(&failed("out of credits", USAGE_LIMIT), &user, false, false),
            None
        );
        assert_eq!(
            judged(&failed("stopped", INTERRUPTED), &user, false, false),
            None
        );
        let outside = Outcome::failed(clarp_kernel::failures::ended_from_outside("SIGTERM"));
        assert_eq!(judged(&outside, &user, false, false), None);
        assert_eq!(
            judged(
                &Outcome::stopped(clarp_kernel::control::Control::by("user")),
                &user,
                false,
                false
            ),
            None
        );
        let long = "x".repeat(200);
        let How::Failed { reason } =
            judged(&failed(&long, "unknown"), &user, false, false).unwrap()
        else {
            panic!("failed");
        };
        assert_eq!(reason.chars().count(), clarp_experience::REASON_CHARS);
    }

    #[test]
    fn a_hidden_coordination_reply_is_an_answer_and_only_a_turn_with_no_reply_or_note_is_empty() {
        use clarp_kernel::conversation::{Message, Note, Reply};
        let reply = |turn, text: &str, origin| {
            Entry::Reply(Reply {
                id: format!("r-{turn}"),
                turn,
                text: text.into(),
                origin,
                ..Reply::default()
            })
        };
        let from_an_agent = Origin::Agent {
            agent_id: "maximus".into(),
        };
        assert!(said([&reply(7, "done", from_an_agent.clone())], 7));
        assert!(said(
            [
                &reply(6, "earlier turn", Origin::User),
                &Entry::Note(Note {
                    id: "n".into(),
                    turn: 7,
                    text: "note".into(),
                    trace_id: None,
                }),
            ],
            7
        ));
        let message = Entry::Message(Message::default());
        assert!(!said(
            [&message, &reply(6, "earlier turn", Origin::User)],
            7
        ));
        assert!(!said([&reply(7, "  \n", from_an_agent)], 7));
    }

    #[test]
    fn two_failed_turns_open_one_among_good_ones_does_not_and_a_lone_failed_turn_does() {
        let now = START;
        let good = |turn, at| ended(turn, at, How::Answered);
        let two = [
            good(1, now - 50 * MINUTE),
            ended(2, now - 40 * MINUTE, crash("process exited 1")),
            ended(3, now - 10 * MINUTE, How::Empty),
            good(4, now - 5 * MINUTE),
        ];
        assert_eq!(
            seen(&two, &[], now)[&(KIND.into(), "deepseek".into())],
            "2 of 4 deepseek turns on host-test in the last hour did not reach the chat: empty; failed: process exited 1. The newest at 07:50, agent kai-3."
        );
        let quiet = [
            good(1, now - 50 * MINUTE),
            ended(2, now - 45 * MINUTE, How::Silent),
            ended(3, now - 40 * MINUTE, How::Silent),
        ];
        assert!(seen(&quiet, &[], now).is_empty());
        let one = [
            good(1, now - 50 * MINUTE),
            ended(2, now - 40 * MINUTE, crash("process exited 1")),
            good(3, now - 5 * MINUTE),
        ];
        assert!(seen(&one, &[], now).is_empty());
        assert!(seen(&one, &["deepseek"], now).contains_key(&(KIND.into(), "deepseek".into())));
    }

    #[test]
    fn told_at_once_again_only_after_an_hour_with_changed_text_and_cleared_after_a_quiet_hour() {
        let settings = Settings::from_section(Some(
            &toml::from_str(
                "front_desk = 'desk-a@host-a'\n[owners]\nbackend_failures = ['owner-b@host-a', 'owner-c']\n",
            )
            .unwrap(),
        ));
        let directory = Directory::default();
        let zone = TimeZone::UTC;
        let mut book = Book::default();
        let mut pass = |at: i64, told: Vec<Ended>| {
            fold(&mut book.turns, told, at);
            let open = book
                .rows
                .iter()
                .filter(|row| row.kind == KIND && row.cleared_at.is_none())
                .map(|row| row.subject.clone())
                .collect();
            let mut seen = Seen::default();
            findings(&mut seen, &book.turns, &open, "host-b", &zone, at);
            book.owed.clear();
            book.reconcile(seen, &settings, &directory, &zone, at);
            book.owed
                .iter()
                .filter(|owed| !matches!(owed.notice, Notice::Summary(_)))
                .map(|owed| (owed.to.clone(), owed.notice.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            pass(START, vec![ended(1, START, crash("exit 1"))]).len(),
            3
        );
        assert!(pass(START + MINUTE, Vec::new()).is_empty());
        assert!(
            pass(
                START + 20 * MINUTE,
                vec![ended(2, START + 20 * MINUTE, How::Empty)]
            )
            .is_empty()
        );
        let again = pass(
            START + 61 * MINUTE,
            vec![ended(3, START + 61 * MINUTE, How::Answered)],
        );
        let to: Vec<_> = again.iter().map(|(to, _)| to.as_str()).collect();
        assert_eq!(to, ["owner-b@host-a", "owner-c", "desk-a@host-a"]);
        assert!(
            again
                .iter()
                .all(|(_, notice)| matches!(notice, Notice::Update(..)))
        );
        assert!(pass(START + 75 * MINUTE, Vec::new()).is_empty());
        let cleared = pass(START + 81 * MINUTE, Vec::new());
        assert_eq!(cleared.len(), 3);
        assert!(
            cleared
                .iter()
                .all(|(_, notice)| matches!(notice, Notice::Clear(_)))
        );
    }
}
