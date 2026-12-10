use super::Entry;

#[allow(unused_imports)]
pub use clarp_presenter::settings::{as_typed, near, score};

/// How well `query` matches an entry in the app's language or in English:
/// the better of the two, so a setting is found by its English words too.
pub fn entry_score(query: &str, entry: &Entry) -> Option<u32> {
    let english = score(query, entry.label, entry.aliases, entry.description);
    if clarp_core::i18n::current() == "en" {
        return english;
    }
    let shown = score(
        query,
        &entry.label_text(),
        entry.aliases,
        &entry.description_text(),
    );
    shown.max(english)
}
