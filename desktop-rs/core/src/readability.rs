//! The same measurements power the build gate, Theme Studio and the audit CLI.
pub use beauty_compiler::readability::*;
use crate::reading_theme::themes;

/// Every failure of every bundled theme.
pub fn all_failures() -> Vec<String> {
    themes().iter().flat_map(failures).collect()
}
