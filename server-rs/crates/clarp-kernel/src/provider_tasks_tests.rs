use super::*;

#[test]
fn replay_entry_newest_first_keeps_newest_session_and_returns_records() {
    let older = JournalEntry {
        native: "nat-1".into(),
        session: Session {
            revision: 1,
            bound_at: 100,
            ..Session::default()
        },
        records: Vec::new(),
    };
    let newer = JournalEntry {
        native: "nat-1".into(),
        session: Session {
            revision: 5,
            bound_at: 100,
            ..Session::default()
        },
        records: Vec::new(),
    };
    let mut sessions = std::collections::BTreeMap::new();
    let r_new =
        replay_entry_newest_first(&serde_json::to_vec(&newer).unwrap(), &mut sessions).unwrap();
    let r_old =
        replay_entry_newest_first(&serde_json::to_vec(&older).unwrap(), &mut sessions).unwrap();
    assert!(r_new.is_empty() && r_old.is_empty());
    assert_eq!(sessions.get("nat-1").unwrap().revision, 5);
}
