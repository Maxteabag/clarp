//! Thin Slint `KeyEvent` <-> `clarp-input` adapter.
//!
//! All context-hierarchical keymap definitions, binding resolution, clash detection,
//! double-press tracking, and JSON import/export live in the pure zero-Slint
//! `clarp-input` crate. This module translates Slint's `slint::platform::Key` text
//! encoding into `clarp_input::keymap::KeyInput` and re-exports the rest verbatim.

#[allow(unused_imports)]
pub use clarp_input::keymap::*;

use slint::platform::Key;

/// Maps a Slint key event's text and modifier flags into a canonical keymap chord
/// ("Ctrl+Alt+V", "Shift+Tab", "Escape", "E"), or `None` for a bare modifier.
pub fn chord(text: &str, control: bool, alt: bool, shift: bool) -> Option<String> {
    let modifiers = [
        Key::Control,
        Key::Alt,
        Key::AltGr,
        Key::Shift,
        Key::ShiftR,
        Key::Meta,
        Key::MetaR,
        Key::ControlR,
    ];
    if modifiers.iter().any(|m| slint::SharedString::from(*m) == text) {
        return normalize_chord(KeyInput::Named(NamedKey::Modifier), control, alt, shift);
    }
    let named = [
        (Key::Escape, NamedKey::Escape),
        (Key::Tab, NamedKey::Tab),
        (Key::Backtab, NamedKey::Backtab),
        (Key::Return, NamedKey::Return),
        (Key::LeftArrow, NamedKey::Left),
        (Key::RightArrow, NamedKey::Right),
        (Key::UpArrow, NamedKey::Up),
        (Key::DownArrow, NamedKey::Down),
        (Key::Home, NamedKey::Home),
        (Key::End, NamedKey::End),
        (Key::PageUp, NamedKey::PageUp),
        (Key::PageDown, NamedKey::PageDown),
        (Key::Delete, NamedKey::Delete),
        (Key::Backspace, NamedKey::Backspace),
        (Key::F1, NamedKey::F1),
        (Key::F2, NamedKey::F2),
        (Key::F3, NamedKey::F3),
        (Key::F4, NamedKey::F4),
        (Key::F5, NamedKey::F5),
        (Key::F6, NamedKey::F6),
        (Key::F7, NamedKey::F7),
        (Key::F8, NamedKey::F8),
        (Key::F9, NamedKey::F9),
        (Key::F10, NamedKey::F10),
        (Key::F11, NamedKey::F11),
        (Key::F12, NamedKey::F12),
        (Key::Space, NamedKey::Space),
    ];
    let input = named
        .iter()
        .find(|(k, _)| slint::SharedString::from(*k) == text)
        .map_or(KeyInput::Text(text), |(_, k)| KeyInput::Named(*k));
    normalize_chord(input, control, alt, shift)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slint_key_adapter_maps_named_and_modifier_keys() {
        let key = |k: Key| slint::SharedString::from(k).to_string();
        assert_eq!(chord(&key(Key::Escape), false, false, false).as_deref(), Some("Escape"));
        assert_eq!(chord(&key(Key::Backtab), false, false, true).as_deref(), Some("Shift+Tab"));
        assert_eq!(chord(&key(Key::F5), false, false, true).as_deref(), Some("Shift+F5"));
        assert_eq!(chord(&key(Key::Control), true, false, false), None);
        assert_eq!(chord("v", true, true, false).as_deref(), Some("Ctrl+Alt+V"));
    }
}
