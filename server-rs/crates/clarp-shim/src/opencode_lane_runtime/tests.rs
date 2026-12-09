#![allow(clippy::unwrap_used)]

use serde_json::json;

use super::serve::{Unheard, last_line};
use super::steer::{MessageIds, StoreOrder, any_taken_in, proven, taken_in};

#[test]
fn a_server_that_ended_unheard_says_the_last_line_it_wrote() {
    // What OpenCode 1.18 wrote when another server held its database (issue 908).
    let said = "\u{1b}[91m\u{1b}[1mError: \u{1b}[0mUnexpected error\n\ndatabase is locked\n";
    assert_eq!(last_line(said), "database is locked");
    assert_eq!(last_line(""), "");
    assert_eq!(last_line("\n  \n"), "");
    let unheard = |said: String| Unheard { said, ended: true };
    assert_eq!(
        unheard(last_line(said)).to_string(),
        "OpenCode did not say where it listens: database is locked"
    );
    assert_eq!(
        unheard(String::new()).to_string(),
        "OpenCode did not say where it listens"
    );
    assert_eq!(last_line(&"x".repeat(400)).len(), 300);
}

#[test]
fn an_answer_takes_in_every_message_up_to_its_parent() {
    let mut ids = MessageIds::default();
    let (first, second) = (
        ids.next(1_795_619_200_256).unwrap(),
        ids.next(1_795_619_200_300).unwrap(),
    );
    // OpenCode read both together and named the last as the answer's parent (issue 862).
    assert!(taken_in(&first, &second));
    assert!(taken_in(&second, &second));
    // An answer to what came before them took neither in, and a message posted after an
    // answer's parent was not taken in by it.
    let prompt = "msg_2133e9c00001OpenCodeNamed1";
    assert!(!taken_in(&first, prompt));
    let later = ids.next(1_795_619_200_400).unwrap();
    assert!(!taken_in(&later, &second));
    assert!(!taken_in(&first, ""));
}

#[test]
fn only_an_answer_to_one_of_the_turns_own_steers_from_it_on_proves_it_read() {
    let answer = |parent: &str| json!({"info": {"role": "assistant", "parentID": parent}});
    let asked = |id: &str| json!({"info": {"role": "user", "id": id}});
    let posted: Vec<(String, String)> = ["b", "c", "d"]
        .iter()
        .map(|m| ((*m).to_owned(), format!("u-{m}")))
        .collect();
    // Answered itself, or with a steer the lane posted after it (issue 862).
    assert!(proven(
        &json!([answer("b")]),
        &posted,
        &StoreOrder::default(),
        "b"
    ));
    assert!(proven(
        &json!([asked("b"), asked("c"), answer("c")]),
        &posted,
        &StoreOrder::default(),
        "b"
    ));
    // An answer to a steer posted before it, to a message not of this turn (whatever its id
    // or place says: a clock that stepped back), or none: no proof (issue 864).
    assert!(!proven(
        &json!([answer("b")]),
        &posted,
        &StoreOrder::default(),
        "c"
    ));
    let ahead = "msg_ffffffffffffA";
    assert!(!proven(
        &json!([asked(ahead), answer(ahead), asked("d")]),
        &posted,
        &StoreOrder::default(),
        "d"
    ));
    assert!(!proven(
        &json!([asked("d")]),
        &posted,
        &StoreOrder::default(),
        "d"
    ));
    assert!(!proven(
        &json!({"not": "a list"}),
        &posted,
        &StoreOrder::default(),
        "b"
    ));
    assert!(!proven(
        &json!([answer("x")]),
        &posted,
        &StoreOrder::default(),
        "x"
    ));
    // A clock that stepped back between two posts: the later steer's id sorts before the
    // earlier one's. Post order decides, and the earlier is still proven by it.
    let mut ids = MessageIds::default();
    let earlier = ids.next(1_795_619_200_400).unwrap();
    let later = ids.next(1_795_619_200_100).unwrap();
    assert!(later < earlier);
    let skewed = vec![
        (earlier.clone(), "u-1".to_owned()),
        (later.clone(), "u-2".to_owned()),
    ];
    assert!(proven(
        &json!([asked(&earlier), asked(&later), answer(&later)]),
        &skewed,
        &StoreOrder::default(),
        &earlier
    ));
    assert!(!proven(
        &json!([answer(&earlier)]),
        &skewed,
        &StoreOrder::default(),
        &later
    ));
    // An older answer whose parent is the turn's prompt, stored before the steer but with an
    // id that sorts after it (a clock step): message order says the steer was taken in, but
    // the answer's parent is no steer of this turn, so nothing proves it.
    let prompt = ids.next(1_795_619_200_900).unwrap();
    let steer = ids.next(1_795_619_200_500).unwrap();
    assert!(taken_in(&steer, &prompt), "order alone says taken in");
    let list = json!([asked(&prompt), answer(&prompt), asked(&steer)]);
    assert!(!proven(
        &list,
        &[(steer.clone(), "u-s".to_owned())],
        &StoreOrder::default(),
        &steer,
    ));
}

#[test]
fn an_answer_after_opencodes_compaction_proves_the_steers_it_stored_before_its_go_on() {
    let asked = |id: &str| json!({"info": {"role": "user", "id": id}});
    let answer = |parent: &str| json!({"info": {"role": "assistant", "parentID": parent}});
    let summary = |parent: &str| {
        json!({"info": {"role": "assistant", "parentID": parent, "mode": "compaction",
               "agent": "compaction", "summary": true}})
    };
    let posted: Vec<(String, String)> = ["b", "c", "e", "t"]
        .iter()
        .map(|m| ((*m).to_owned(), format!("u-{m}")))
        .collect();
    // What OpenCode told as stored, in its order (issue 878): b before its compaction, c
    // while it summarized, then its go-on message; t, posted earlier, stored only after it
    // (its post answers before it is stored), and e after it.
    let mut order = StoreOrder::default();
    for info in [
        json!({"role": "user", "id": "b"}),
        json!({"role": "user", "id": "compaction"}),
        summary("compaction")["info"].clone(),
        json!({"role": "user", "id": "c"}),
        json!({"role": "user", "id": "go-on"}),
        json!({"role": "user", "id": "t"}),
        json!({"role": "user", "id": "e"}),
    ] {
        order.told(&info, &posted);
    }
    let list = json!([
        asked("b"),
        asked("compaction"),
        summary("compaction"),
        asked("c"),
        asked("go-on"),
        asked("t"),
        answer("go-on"),
        asked("e"),
    ]);
    assert!(proven(&list, &posted, &order, "b"));
    assert!(
        proven(&list, &posted, &order, "c"),
        "stored while it summarized"
    );
    assert!(
        !proven(&list, &posted, &order, "t"),
        "posted before, stored after"
    );
    assert!(!proven(&list, &posted, &order, "e"));
    // Not seen stored at all (no mark): runs once.
    assert!(!proven(&list, &posted, &StoreOrder::default(), "b"));
    // The stored list must agree: no compaction's summary right before the go-on message, or
    // only the summary itself, proves nothing.
    let list = json!([asked("b"), asked("go-on"), answer("go-on")]);
    assert!(!proven(&list, &posted, &order, "b"));
    let list = json!([asked("b"), asked("compaction"), summary("compaction")]);
    assert!(!proven(&list, &posted, &order, "b"));
    // An ordinary message of OpenCode's after an ordinary answer is no go-on message.
    let mut plain = StoreOrder::default();
    for info in [
        json!({"role": "user", "id": "b"}),
        json!({"role": "assistant", "id": "x"}),
        json!({"role": "user", "id": "other"}),
    ] {
        plain.told(&info, &posted);
    }
    assert!(plain.go_on.is_empty());
}

#[test]
fn at_the_idle_a_message_answered_with_a_later_one_counts_as_answered() {
    let mut ids = MessageIds::default();
    let (unread, later, after) = (
        ids.next(1_795_619_200_256).unwrap(),
        ids.next(1_795_619_200_300).unwrap(),
        ids.next(1_795_619_200_400).unwrap(),
    );
    let answer = |parent: &str| json!({"info": {"role": "assistant", "parentID": parent}});
    let asked = |message: &str| json!({"info": {"role": "user", "id": message}});
    // OpenCode answered the unread message together with a later one: the answer names the
    // later one (issue 862).
    let list = json!([asked(&unread), asked(&later), answer(&later)]);
    assert!(any_taken_in(&list, &[(unread.clone(), "u".into())]));
    // An answer before it, or a user message alone, is no answer to it.
    let list = json!([answer("msg_2133e9c00001OpenCodeNamed1"), asked(&after)]);
    assert!(!any_taken_in(&list, &[(unread.clone(), "u".into())]));
    let list = json!([answer(&unread)]);
    assert!(!any_taken_in(&list, &[(after, "a".into())]));
}

#[test]
fn the_lanes_messages_are_named_in_opencodes_ascending_form() {
    let mut ids = MessageIds::default();
    let first = ids.next(1_795_619_200_256).unwrap();
    let same = ids.next(1_795_619_200_256).unwrap();
    let later = ids.next(1_795_619_200_257).unwrap();
    // A message OpenCode named in that millisecond, first of it (`msg_2133e9d00001...`).
    assert_eq!(&first[..16], "msg_2133e9d00001", "{first}");
    assert_eq!(&same[..16], "msg_2133e9d00002", "{same}");
    assert_eq!(&later[..16], "msg_2133e9d01001", "{later}");
    for id in [&first, &same, &later] {
        assert_eq!(id.len(), 30, "{id}");
        assert!(id[16..].bytes().all(|b| b.is_ascii_alphanumeric()), "{id}");
    }
    assert!(first[..16] < same[..16] && same[..16] < later[..16]);
}
