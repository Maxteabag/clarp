use slint::{Model, ModelRc, VecModel};

use super::refresh::{name_letters, sync_rows};
use crate::ChatRow;

fn row(session: &str, name: &str, busy: bool) -> ChatRow {
    ChatRow {
        session: session.into(),
        name: name.into(),
        busy,
        ..ChatRow::default()
    }
}

#[test]
fn non_busy_chat_rows_never_allocate_letters_and_busy_rows_reuse_and_clear() {
    let model = VecModel::<ChatRow>::default();

    // Idle rows must stay on `ModelRc::default()`, even if an input carried letters.
    let mut stray_idle = row("idle-a", "Alice", false);
    stray_idle.letters = name_letters("Alice");
    sync_rows(
        &model,
        vec![
            stray_idle,
            row("idle-b", "Bob", false),
            row("busy-c", "Cara", true),
            row("busy-empty", "", true),
        ],
    );
    assert_eq!(model.row_count(), 4);
    assert_eq!(model.row_data(0).unwrap().letters, ModelRc::default());
    assert_eq!(model.row_data(0).unwrap().letters.row_count(), 0);
    assert_eq!(model.row_data(1).unwrap().letters, ModelRc::default());
    assert_eq!(model.row_data(1).unwrap().letters.row_count(), 0);
    let cara_letters = model.row_data(2).unwrap().letters;
    let chars: Vec<String> = cara_letters.iter().map(|s| s.to_string()).collect();
    assert_eq!(chars, vec!["C", "a", "r", "a"]);
    assert_eq!(model.row_data(3).unwrap().letters, ModelRc::default());

    // Reordering busy-c to index 0 preserves its exact `ModelRc` handle (zero reallocation).
    sync_rows(
        &model,
        vec![
            row("busy-c", "Cara", true),
            row("idle-a", "Alice", false),
            row("idle-b", "Bob", false),
        ],
    );
    assert_eq!(model.row_count(), 3);
    assert_eq!(
        model.row_data(0).unwrap().letters,
        cara_letters,
        "reordered busy row reuses existing shimmer letters ModelRc"
    );
    assert_eq!(model.row_data(1).unwrap().letters, ModelRc::default());
    assert_eq!(model.row_data(2).unwrap().letters, ModelRc::default());

    // Transitioning busy -> idle clears letters cleanly back to `ModelRc::default()`.
    sync_rows(
        &model,
        vec![
            row("busy-c", "Cara", false),
            row("idle-a", "Alice", false),
            row("idle-b", "Bob", false),
        ],
    );
    let cleared = model.row_data(0).unwrap();
    assert!(!cleared.busy);
    assert_eq!(cleared.letters, ModelRc::default());
    assert_eq!(cleared.letters.row_count(), 0);
}
