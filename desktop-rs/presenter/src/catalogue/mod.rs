//! Toolkit-free command & settings catalogue metadata, fuzzy entry scoring,
//! and deterministic tie-break ordering (`Ctrl+K` palette & Settings page).

pub mod commands;
pub mod settings_entries;

pub use commands::ENTRIES;

use crate::settings::{CompiledQuery, local, score_compiled};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    /// Other names: synonyms, verbs, British and American spellings, old labels.
    pub aliases: &'static [&'static str],
    pub group: &'static str,
    /// The actions whose keys reach it (shown beside a setting).
    pub actions: &'static [&'static str],
}

/// English kept in a `const` or a static table and marked for the catalog:
/// `en::tr!("Text")` is the text itself, and `tools/i18n-export` reads it as
/// it reads `tr!` (with its `// i18n:` note). It stays English where it is
/// kept, so it identifies and finds things in English, and is translated
/// where it is drawn, with `local`.
pub mod en {
    #[macro_export]
    #[doc(hidden)]
    macro_rules! __presenter_en_tr {
        ($text:literal $(,)?) => {
            $text
        };
    }
    pub use crate::__presenter_en_tr as tr;
}

impl Entry {
    /// The label in the app's language.
    pub fn label_text(&self) -> String {
        local(self.label)
    }

    /// The description in the app's language.
    pub fn description_text(&self) -> String {
        local(self.description)
    }
}

pub const fn e(
    id: &'static str,
    label: &'static str,
    group: &'static str,
    description: &'static str,
    aliases: &'static [&'static str],
) -> Entry {
    Entry {
        id,
        label,
        description,
        aliases,
        group,
        actions: &[],
    }
}

pub const fn keyed(entry: Entry, actions: &'static [&'static str]) -> Entry {
    Entry { actions, ..entry }
}

/// Words a visibility switch answers to.
#[macro_export]
#[doc(hidden)]
macro_rules! __presenter_shown_aliases {
    ($($alias:literal),* $(,)?) => {
        &[$($alias,)* "hide", "show", "toggle", "on off", "visible", "collapse", "expand"]
    };
}
pub use crate::__presenter_shown_aliases as shown;

/// Ties in a search: the window's parts first, left to right, then the
/// settings in their page order, then the commands.
pub const FIRST: &[&str] = &[
    "nav-rail",
    "explorer",
    "avatar-size",
    "compact-explorer",
    "live-preview",
    "workspace-bar",
    "shortcut-bar",
    "minimal-ui",
    "timestamps",
];

/// How well a precompiled `query` matches an entry in the app's language or in
/// English: the better of the two, so a setting is found by its English words too.
pub fn entry_score_compiled(query: &CompiledQuery, entry: &Entry) -> Option<u32> {
    let english = score_compiled(query, entry.label, entry.aliases, entry.description);
    if clarp_core::i18n::current() == "en" {
        return english;
    }
    let shown = score_compiled(
        query,
        &entry.label_text(),
        entry.aliases,
        &entry.description_text(),
    );
    shown.max(english)
}

/// How well `query` matches an entry in the app's language or in English:
/// the better of the two, so a setting is found by its English words too.
pub fn entry_score(query: &str, entry: &Entry) -> Option<u32> {
    let compiled = CompiledQuery::new(query);
    entry_score_compiled(&compiled, entry)
}

/// Finds a static command entry by id.
pub fn find_command(id: &str) -> Option<Entry> {
    ENTRIES.iter().find(|entry| entry.id == id).copied()
}

/// Ranks a slice of entries for `query`, breaking ties by input order.
/// Uses a fast exact-match pass first, only falling back to edit-distance
/// typo tolerance when no entry matches as typed.
pub fn rank_entries<'a>(entries: &'a [Entry], query: &str) -> Vec<&'a Entry> {
    let compiled = CompiledQuery::new(query);
    let is_english = clarp_core::i18n::current() == "en";
    let score_pass = |allow_fuzzy: bool| -> Vec<(u32, usize, &Entry)> {
        entries
            .iter()
            .enumerate()
            .filter_map(|(i, entry)| {
                let english = crate::settings::score_compiled_with_opts(
                    &compiled,
                    entry.label,
                    entry.aliases,
                    entry.description,
                    "",
                    allow_fuzzy,
                );
                let s = if is_english {
                    english
                } else {
                    let shown = crate::settings::score_compiled_with_opts(
                        &compiled,
                        &entry.label_text(),
                        entry.aliases,
                        &entry.description_text(),
                        "",
                        allow_fuzzy,
                    );
                    shown.max(english)
                };
                s.map(|s| (s, i, entry))
            })
            .collect()
    };
    let mut hits = score_pass(false);
    if hits.is_empty() && !compiled.is_empty() {
        hits = score_pass(true);
    }
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    hits.into_iter().map(|(_, _, entry)| entry).collect()
}

/// Computes deterministic tie-break order given setting ids in settings-page order.
pub fn order_index(id: &str, setting_ids: &[&str]) -> usize {
    if let Some(at) = FIRST.iter().position(|first| *first == id) {
        return at;
    }
    match setting_ids.iter().position(|s| *s == id) {
        Some(at) => FIRST.len() + at,
        None => {
            FIRST.len()
                + setting_ids.len()
                + ENTRIES
                    .iter()
                    .position(|entry| entry.id == id)
                    .unwrap_or(ENTRIES.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_command_and_static_setting_entry_is_valid_and_unique() {
        let mut seen = HashSet::new();
        for entry in ENTRIES.iter().chain(settings_entries::ALL.iter()) {
            assert!(!entry.id.is_empty());
            assert!(!entry.label.is_empty(), "{} has no label", entry.id);
            assert!(
                entry.description.len() > 10 && !entry.description.contains('\n'),
                "{} needs a one-line description",
                entry.id
            );
            assert!(entry.aliases.len() >= 2, "{} needs at least two aliases", entry.id);
            assert!(seen.insert(entry.id), "duplicate entry id {}", entry.id);
        }
    }

    #[test]
    fn command_lookup_and_ranking_find_expected_matches() {
        assert!(find_command("split-right").is_some());
        assert!(find_command("no-such-command").is_none());

        let ranked = rank_entries(ENTRIES, "split");
        let top2: Vec<&str> = ranked.iter().take(2).map(|e| e.id).collect();
        assert_eq!(top2, vec!["split-right", "split-down"]);

        let zoom = rank_entries(ENTRIES, "zoom in");
        assert_eq!(zoom[0].id, "chat-zoom-in");
    }

    #[test]
    fn static_setting_entries_match_english_and_british_spellings() {
        let ranked_uk = rank_entries(settings_entries::ALL, "colour");
        assert_eq!(ranked_uk[0].id, "reading-theme");
        let ranked_us = rank_entries(settings_entries::ALL, "color");
        assert_eq!(ranked_us[0].id, "reading-theme");
        let ranked_nav = rank_entries(settings_entries::ALL, "navigation rail");
        assert_eq!(ranked_nav[0].id, "nav-rail");
    }

    #[test]
    fn order_index_prioritizes_first_then_settings_then_commands() {
        let setting_ids = ["timestamps", "reading-theme", "nav-rail"];
        assert_eq!(order_index("nav-rail", &setting_ids), 0);
        assert!(order_index("reading-theme", &setting_ids) < order_index("split-right", &setting_ids));
        assert!(order_index("split-right", &setting_ids) < order_index("unknown-id", &setting_ids));
    }
}
