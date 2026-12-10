pub use clarp_presenter::catalogue::ENTRIES;

use super::{Entry, SETTINGS, setting, settings};

/// A setting's or a command's text.
pub fn find(id: &str) -> Option<Entry> {
    setting(id)
        .map(|s| s.entry)
        .or_else(|| clarp_presenter::catalogue::find_command(id))
}

/// Every setting's and command's text, in `order`.
pub fn entries() -> Vec<Entry> {
    let mut all: Vec<Entry> = settings()
        .iter()
        .map(|s| s.entry)
        .chain(ENTRIES.iter().copied())
        .collect();
    all.sort_by_key(|entry| order(entry.id));
    all
}

/// The entry's place in a tie.
pub fn order(id: &str) -> usize {
    SETTINGS.with(|all| {
        let ids: Vec<&str> = all.iter().map(|s| s.entry.id).collect();
        clarp_presenter::catalogue::order_index(id, &ids)
    })
}
