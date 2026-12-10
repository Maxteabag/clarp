use slint::{Model, ModelRc, VecModel};

use super::refresh::{name_letters, resolve_compact_width, sync_rows};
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

#[test]
fn compact_sidebar_width_stays_frozen_while_traversing_or_hovering() {
    // Initial computation always runs before width is initialized, even if
    // the sidebar is already focused or under the pointer.
    assert_eq!(
        resolve_compact_width(200.0, 168.0, false, true),
        Some(168.0),
        "initial compact width computes even when list is held"
    );

    // Once initialized, keyboard focus or pointer hover freezes width updates
    // so arrow-key traversal never jumps the sidebar column.
    assert_eq!(
        resolve_compact_width(168.0, 214.0, true, true),
        None,
        "compact width stays frozen while traversing or hovering the sidebar"
    );

    // Sub-0.5px jitter is ignored even when released.
    assert_eq!(
        resolve_compact_width(168.0, 168.3, true, false),
        None,
        "sub-half-pixel delta does not trigger a layout update"
    );

    // Leaving the sidebar lets the deferred width update catch up cleanly.
    assert_eq!(
        resolve_compact_width(168.0, 214.0, true, false),
        Some(214.0),
        "compact width catches up once sidebar focus/hover leaves"
    );

    // Resetting initialized (e.g. toggling compact mode in Settings) allows
    // immediate recomputation even if held.
    assert_eq!(
        resolve_compact_width(214.0, 182.0, false, true),
        Some(182.0),
        "re-initializing compact width after settings change bypasses hold"
    );
}
