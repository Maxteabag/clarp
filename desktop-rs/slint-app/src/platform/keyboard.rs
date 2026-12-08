//! The modifier keys the window system says are held (winit's
//! `ModifiersChanged`, from the compositor's own keyboard state), set
//! against the ones Slint read on a key: a release the window never saw
//! (an input method or a window switch took it) leaves Slint reading every
//! later key with that modifier, so J arrives as Alt+J and nothing runs.
//!
//! On macOS Slint reads Cmd as `control` and the Control key as `meta`
//! (as Qt does): the window system's report is read the same way, and the
//! Control key also counts as Ctrl for shortcuts, so Cmd+K and Ctrl+K both
//! run Ctrl+K. `CLARP_KEY_TRACE=1` traces every key to stderr.

use std::cell::Cell;

use slint::platform::{Key, WindowEvent};

/// Which modifiers are down.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Modifiers {
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

impl Modifiers {
    /// The window system's modifiers (winit's Control and Super keys) as
    /// Slint reads them on this platform: swapped on macOS.
    pub fn from_window_system(control_key: bool, alt: bool, shift: bool, super_key: bool) -> Self {
        if cfg!(target_os = "macos") {
            Self { control: super_key, alt, shift, meta: control_key }
        } else {
            Self { control: control_key, alt, shift, meta: super_key }
        }
    }

    /// Whether a shortcut reads Ctrl: on macOS Cmd (`control`) or the
    /// Control key (`meta`); elsewhere Ctrl alone (Super is not a shortcut
    /// modifier there).
    pub fn shortcut_control(self) -> bool {
        self.control || (cfg!(target_os = "macos") && self.meta)
    }

    fn any(self) -> bool {
        self.control || self.alt || self.shift || self.meta
    }

    /// The keys that put these down, left and right.
    fn keys(self) -> Vec<Key> {
        let mut keys = Vec::new();
        if self.control {
            keys.extend([Key::Control, Key::ControlR]);
        }
        if self.alt {
            keys.push(Key::Alt);
        }
        if self.shift {
            keys.extend([Key::Shift, Key::ShiftR]);
        }
        if self.meta {
            keys.extend([Key::Meta, Key::MetaR]);
        }
        keys
    }
}

/// The modifiers `read` on a key that `reported` says are up.
pub fn stale_against(read: Modifiers, reported: Modifiers) -> Modifiers {
    Modifiers {
        control: read.control && !reported.control,
        alt: read.alt && !reported.alt,
        shift: read.shift && !reported.shift,
        meta: read.meta && !reported.meta,
    }
}

/// True for a modifier key itself.
pub fn is_modifier(text: &str) -> bool {
    [Key::Control, Key::ControlR, Key::Alt, Key::AltGr, Key::Shift, Key::ShiftR, Key::Meta, Key::MetaR]
        .iter()
        .any(|m| slint::SharedString::from(*m) == text)
}

/// Cmd chords a Mac keeps for itself or the text field: copy, paste, cut,
/// select all, undo/redo, delete to line start, quit, hide, minimise. The
/// Control key still runs the bindings on these (Control+C stops an agent).
const MAC_SYSTEM_CHORDS: &[&str] =
    &["Ctrl+A", "Ctrl+C", "Ctrl+V", "Ctrl+X", "Ctrl+Z", "Ctrl+Shift+Z", "Ctrl+Y", "Ctrl+Backspace", "Ctrl+Q", "Ctrl+H", "Ctrl+M"];

/// On macOS, a Cmd chord that is the system's or the text field's: no
/// binding takes it. Never elsewhere.
pub fn left_to_the_system(chord: &str, held: Modifiers) -> bool {
    cfg!(target_os = "macos") && held.control && MAC_SYSTEM_CHORDS.contains(&chord)
}

/// `CLARP_KEY_TRACE=1`: every key, modifier report and decision to stderr.
pub fn tracing() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("CLARP_KEY_TRACE").is_ok_and(|v| v == "1"))
}

/// Returns the currently selected substring from a focused Slint `TextInput`,
/// if any.
pub fn focused_selected_text(window: &slint::Window) -> Option<String> {
    let inner = i_slint_core::window::WindowInner::from_pub(window);
    let item = inner.focus_item.borrow().upgrade()?;
    let input = item.downcast::<i_slint_core::items::TextInput>()?;
    let pin = input.as_pin_ref();
    let (anchor, cursor) = pin.selection_anchor_and_cursor();
    if anchor == cursor {
        return None;
    }
    let text = pin.text();
    text.get(anchor..cursor).map(str::to_owned)
}

/// True when the currently focused Slint item is a `TextInput` with a non-empty
/// text selection (so `Ctrl+C` copies the selection rather than triggering a
/// window shortcut like `stop-agent`).
pub fn focused_text_has_selection(window: &slint::Window) -> bool {
    focused_selected_text(window).is_some()
}

/// Copies the active `TextInput` selection to BOTH the OS/Wayland clipboard
/// (`platform::clipboard`, via `arboard` with `wayland-data-control`) AND
/// Slint's backend clipboard (so pasting works across XWayland and Wayland
/// apps as well as inside the same Slint window). Returns true when a
/// selection was copied.
pub fn copy_focused_selection(window: &slint::Window) -> bool {
    let Some(selected) = focused_selected_text(window) else {
        return false;
    };
    let _ = crate::platform::clipboard::copy(&selected);
    let inner = i_slint_core::window::WindowInner::from_pub(window);
    inner
        .context()
        .platform()
        .set_clipboard_text(&selected, i_slint_core::platform::Clipboard::DefaultClipboard);
    true
}

/// Syncs text from the OS/Wayland clipboard (`platform::clipboard`) into
/// Slint's backend clipboard before a paste so `Ctrl+V` inside an XWayland
/// window receives text copied in native Wayland apps.
pub fn sync_clipboard_for_paste(window: &slint::Window) {
    if let Some(text) = crate::platform::clipboard::text() {
        let inner = i_slint_core::window::WindowInner::from_pub(window);
        inner
            .context()
            .platform()
            .set_clipboard_text(&text, i_slint_core::platform::Clipboard::DefaultClipboard);
    }
}

/// Pastes from the OS/Wayland clipboard directly into a focused editable
/// `TextInput` (used for `Shift+Insert` / Omarchy Universal Paste `Super+V`).
pub fn paste_into_focused_text(window: &slint::Window) -> bool {
    let inner = i_slint_core::window::WindowInner::from_pub(window);
    let Some(item) = inner.focus_item.borrow().upgrade() else {
        return false;
    };
    let Some(input) = item.downcast::<i_slint_core::items::TextInput>() else {
        return false;
    };
    let pin = input.as_pin_ref();
    if pin.read_only() {
        return false;
    }
    sync_clipboard_for_paste(window);
    pin.paste(&inner.window_adapter(), &item);
    true
}

/// What has the keyboard, for the trace: where it is in the window, what it
/// says it is (a text field with its words), and the nearest element
/// around it that has a name.
pub fn focus_described(window: &slint::Window) -> String {
    use i_slint_core::accessibility::AccessibleStringProperty;
    use i_slint_core::item_tree::ParentItemTraversalMode;
    let inner = i_slint_core::window::WindowInner::from_pub(window);
    let Some(item) = inner.focus_item.borrow().upgrade() else { return "nothing".into() };
    let geometry = item.geometry();
    let origin = item.map_to_window(geometry.origin);
    let field = item.downcast::<i_slint_core::items::TextInput>().map(|input| format!(" text field {:?}", input.as_pin_ref().text()));
    let mut named = None;
    let mut around = Some(item.clone());
    while let Some(current) = around {
        let id = current.accessible_string_property(AccessibleStringProperty::Id).filter(|id| !id.is_empty());
        let label = current.accessible_string_property(AccessibleStringProperty::Label).filter(|label| !label.is_empty());
        if let Some(name) = id.or(label) {
            named = Some(name);
            break;
        }
        around = current.parent_item(ParentItemTraversalMode::StopAtPopups);
    }
    format!(
        "{:?} at {:.0},{:.0} {:.0}x{:.0}{}{} in {:?}",
        item.accessible_role(),
        origin.x,
        origin.y,
        geometry.size.width,
        geometry.size.height,
        if item.is_visible() { "" } else { " (hidden)" },
        field.unwrap_or_default(),
        named.unwrap_or_default()
    )
}

/// A key's text as code points, for the trace ("U+006B 'k'").
pub fn code_points(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() || (c as u32) >= 0xF700 { format!("U+{:04X}", c as u32) } else { format!("U+{:04X} '{c}'", c as u32) })
        .collect::<Vec<_>>()
        .join(" ")
}

thread_local! {
    /// The window system's last word, while no modifier key went by since
    /// (its report on that key is still to come).
    static REPORTED: Cell<Option<Modifiers>> = const { Cell::new(None) };
    /// When a modifier key was last seen without a follow-up `ModifiersChanged`
    /// report yet; expires quickly so a dropped XWayland report never disables
    /// stale-modifier recovery permanently.
    static MODIFIER_SEEN_AT: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
}

/// The window system said which modifiers are held.
pub fn reported(modifiers: Modifiers) {
    if tracing() {
        eprintln!("key-trace: window system modifiers {modifiers:?}");
    }
    MODIFIER_SEEN_AT.with(|t| t.set(None));
    REPORTED.with(|r| r.set(Some(modifiers)));
}

/// A modifier key went down or up; the window system reports on it next.
pub fn modifier_key_seen() {
    MODIFIER_SEEN_AT.with(|t| t.set(Some(std::time::Instant::now())));
    REPORTED.with(|r| r.set(None));
}

/// Releases all modifier keys inside Slint and resets our modifier tracker.
/// Called when the window loses focus (e.g. Hyprland `Super+workspace` or
/// `Alt+Tab`) so a release eaten by the compositor never leaves Slint stuck
/// thinking Ctrl/Alt/Meta/Shift is held when focus returns.
pub fn release_all_modifiers(window: &slint::Window) {
    MODIFIER_SEEN_AT.with(|t| t.set(None));
    REPORTED.with(|r| r.set(Some(Modifiers::default())));
    for key in [
        Key::Control,
        Key::ControlR,
        Key::Alt,
        Key::AltGr,
        Key::Shift,
        Key::ShiftR,
        Key::Meta,
        Key::MetaR,
    ] {
        window.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
    }
}

/// A key Slint read with `read` held: when the window system says some of
/// them are up, they are released and the key is sent again without them
/// (true: the key is taken). Modifier keys themselves pass.
pub fn correct(text: &str, read: Modifiers) -> bool {
    if is_modifier(text) {
        modifier_key_seen();
        return false;
    }
    let reported = match REPORTED.with(Cell::get) {
        Some(mods) => mods,
        None => {
            // If a modifier key arrived more than 250ms ago with no follow-up
            // `ModifiersChanged` (e.g. XWayland swallowed the release across a
            // compositor workspace switch), fall back to empty modifiers so
            // stale Ctrl/Alt/Meta cannot lock out the keyboard forever.
            let expired = MODIFIER_SEEN_AT
                .with(Cell::get)
                .is_some_and(|at| at.elapsed() > std::time::Duration::from_millis(250));
            if expired {
                Modifiers::default()
            } else {
                return false;
            }
        }
    };
    let stale = stale_against(read, reported);
    if !stale.any() {
        return false;
    }
    eprintln!("clarp-slint: keyboard: {stale:?} still down in the window but up in the window system; releasing");
    let text = slint::SharedString::from(text);
    // After this event: Slint is still delivering it.
    let replay = move || {
        use slint::ComponentHandle;
        let Some(window) = crate::window() else { return };
        for key in stale.keys() {
            window.window().dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        }
        window.window().dispatch_event(WindowEvent::KeyPressed { text });
    };
    if let Err(error) = slint::invoke_from_event_loop(replay) {
        eprintln!("clarp-slint: keyboard: cannot send the key again: {error}");
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(control: bool, alt: bool, shift: bool, meta: bool) -> Modifiers {
        Modifiers { control, alt, shift, meta }
    }

    #[test]
    fn a_modifier_the_window_system_calls_up_is_stale() {
        let none = Modifiers::default();
        assert_eq!(stale_against(held(true, false, false, false), none), held(true, false, false, false));
        assert_eq!(stale_against(held(true, true, true, true), none), held(true, true, true, true));
        assert_eq!(stale_against(held(true, true, false, false), held(true, false, false, false)), held(false, true, false, false), "Ctrl really is held");
        assert!(!stale_against(none, held(true, true, true, true)).any(), "held in the window system only is not Slint's to release");
        assert!(!stale_against(held(false, false, true, false), held(false, false, true, false)).any());
    }

    #[test]
    fn stale_modifiers_release_both_sides() {
        assert_eq!(held(true, false, false, false).keys(), [Key::Control, Key::ControlR]);
        assert_eq!(held(false, true, false, true).keys(), [Key::Alt, Key::Meta, Key::MetaR]);
        assert!(Modifiers::default().keys().is_empty());
    }

    #[test]
    fn cmd_and_the_control_key_read_as_slint_reads_them() {
        // winit's Control and Super keys: Cmd is Super on a Mac.
        let cmd = Modifiers::from_window_system(false, false, false, true);
        let control_key = Modifiers::from_window_system(true, false, false, false);
        if cfg!(target_os = "macos") {
            assert_eq!(cmd, held(true, false, false, false), "Cmd is Slint's control");
            assert_eq!(control_key, held(false, false, false, true), "the Control key is Slint's meta");
            assert!(cmd.shortcut_control() && control_key.shortcut_control(), "both run Ctrl shortcuts");
        } else {
            assert_eq!(control_key, held(true, false, false, false));
            assert_eq!(cmd, held(false, false, false, true));
            assert!(control_key.shortcut_control() && !cmd.shortcut_control(), "Super is no Ctrl here");
        }
    }

    #[test]
    fn cmd_k_is_not_mistaken_for_a_stale_modifier() {
        // Cmd+K on a Mac: Slint reads control; the window system's report,
        // read the same way, agrees, so the key is not sent again bare.
        let slint_read = if cfg!(target_os = "macos") { held(true, false, false, false) } else { held(false, false, false, true) };
        reported(Modifiers::from_window_system(false, false, false, true));
        assert!(!correct("k", slint_read), "Cmd+K stays Cmd+K");
        // And the real Control key.
        let slint_read = if cfg!(target_os = "macos") { held(false, false, false, true) } else { held(true, false, false, false) };
        reported(Modifiers::from_window_system(true, false, false, false));
        assert!(!correct("k", slint_read), "Ctrl+K stays Ctrl+K");
    }

    #[test]
    fn cmd_leaves_editing_and_the_systems_chords_alone_on_a_mac_only() {
        let cmd = held(true, false, false, false);
        let control_key = held(false, false, false, true);
        for chord in ["Ctrl+C", "Ctrl+V", "Ctrl+X", "Ctrl+A", "Ctrl+Z", "Ctrl+Shift+Z", "Ctrl+Backspace", "Ctrl+Q", "Ctrl+H", "Ctrl+M"] {
            assert_eq!(left_to_the_system(chord, cmd), cfg!(target_os = "macos"), "Cmd {chord}");
            assert!(!left_to_the_system(chord, control_key), "the Control key keeps {chord}");
        }
        for chord in ["Ctrl+K", "Ctrl+F", "Ctrl+T", "Ctrl+W", "Ctrl+J", "Ctrl+Shift+P", "Ctrl+Alt+,"] {
            assert!(!left_to_the_system(chord, cmd), "Cmd {chord} is a binding");
        }
    }

    #[test]
    fn code_points_name_each_character() {
        assert_eq!(code_points("k"), "U+006B 'k'");
        assert_eq!(code_points("\u{1b}"), "U+001B");
        assert_eq!(code_points("\u{F700}"), "U+F700");
    }

    #[test]
    fn a_modifier_key_waits_for_the_window_systems_report() {
        reported(Modifiers::default());
        // Ctrl goes down: until the window system reports it, nothing is stale.
        assert!(!correct(&slint::SharedString::from(Key::Control), held(true, false, false, false)));
        assert_eq!(REPORTED.with(Cell::get), None);
        assert!(!correct("k", held(true, false, false, false)), "Ctrl+K before the report is Ctrl+K");
        reported(held(true, false, false, false));
        assert!(!correct("k", held(true, false, false, false)), "and after a report that Ctrl is held");
    }
}
