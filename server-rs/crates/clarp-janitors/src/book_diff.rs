//! Pure per-table diffing for the janitors' book persistence layout.

use serde_json::Value;

/// Fleet store record kind for the root janitors book document (fields outside its tables).
pub const BOOK_KIND: &str = "janitors";

/// Single key used for the root janitors book document.
pub const ALL_KEY: &str = "all";

/// Mapping from JSON field names on the serialized book to their per-row fleet store kinds.
pub const BOOK_TABLES: [(&str, &str); 7] = [
    ("configs", "janitor-config"),
    ("triggers", "janitor-trigger"),
    ("builtins", "janitor-builtin"),
    ("runs", "janitor-run"),
    ("progress", "janitor-progress"),
    ("creations", "janitor-creation"),
    ("alerts", "janitor-alert"),
];

/// A changed or added record row `(kind, key, json_bytes)`.
pub type BookRow = (&'static str, String, Vec<u8>);

/// A removed record key `(kind, key)`.
pub type BookGone = (&'static str, String);

/// Returns `true` when a persisted root book JSON object still contains non-empty embedded tables
/// (indicating a legacy whole-book record that should be migrated to split per-row tables).
pub fn has_legacy_whole_tables(whole: &Value) -> bool {
    BOOK_TABLES.iter().any(|(table, _)| {
        whole[table]
            .as_object()
            .is_some_and(|rows| !rows.is_empty())
    })
}

/// Computes the minimal set of changed/added table rows, removed table keys, and root document
/// update between `before` (if any) and `after`.
pub fn diff_book_values(before: Option<Value>, mut after: Value) -> (Vec<BookRow>, Vec<BookGone>) {
    let mut before = before.unwrap_or(Value::Null);
    let (mut rows, mut gone) = (Vec::new(), Vec::new());

    for (table, kind) in BOOK_TABLES {
        let take_table = |book: &mut Value| {
            book.as_object_mut()
                .and_then(|fields| fields.remove(table))
                .unwrap_or(Value::Null)
        };
        let (now, was) = (take_table(&mut after), take_table(&mut before));
        let (now, was) = (
            now.as_object().cloned().unwrap_or_default(),
            was.as_object().cloned().unwrap_or_default(),
        );
        for (key, row) in &now {
            if was.get(key) != Some(row) {
                rows.push((
                    kind,
                    key.clone(),
                    serde_json::to_vec(row).unwrap_or_default(),
                ));
            }
        }
        let went = was.keys().filter(|key| !now.contains_key(*key));
        gone.extend(went.map(|key| (kind, key.clone())));
    }

    if after != before {
        rows.push((
            BOOK_KIND,
            ALL_KEY.to_string(),
            serde_json::to_vec(&after).unwrap_or_default(),
        ));
    }
    (rows, gone)
}
