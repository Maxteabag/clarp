//! Pure, toolkit-free input subsystem for the Clarp desktop:
//!
//! - [`keymap`]: context-hierarchical keyboard bindings, chord parsing, double-press
//!   detection, clash detection, and JSON profile import/export.
//! - [`vim`]: modal Vim normal-mode state machine, counts, leader sequences,
//!   which-key hints, ex-command parser/completer, and smart-case transcript search.
//!
//! This crate intentionally depends only on `clarp-core` and `serde_json` — zero
//! Slint, GUI, Tokio, or Engine dependencies — so the entire input layer compiles
//! and tests headlessly in milliseconds.

pub mod keymap;
pub mod vim;

/// English kept in a `const` or static table and marked for the i18n catalog:
/// `en::tr!("Text")` evaluates to the literal itself, and `tools/i18n_catalog.py`
/// extracts it with its `// i18n:` note. Translate at render time via [`local`].
pub mod en {
    #[macro_export]
    #[doc(hidden)]
    macro_rules! __input_en_tr {
        ($text:literal $(,)?) => {
            $text
        };
    }
    pub use crate::__input_en_tr as tr;
}

/// Translates a catalog-marked English string in the app's current language.
pub fn local(english: &str) -> String {
    if english.is_empty() {
        return String::new();
    }
    clarp_core::i18n::translate("", english, "", None, &[])
}
