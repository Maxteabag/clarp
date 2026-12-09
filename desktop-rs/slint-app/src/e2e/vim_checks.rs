//! `--check vim`: the window driven by keys alone, no Ctrl: Escape to
//! Normal, the explorer and back to switch chats, scrolling with counts,
//! `gg`/`G`, searching the chat with `/`, `n` and `N`, copying a message
//! with `y`, turns with `[` and `]`, the leader's which-key panel, splits
//! and tabs from the leader and the command line, settings and back, and
//! Insert typing letters as letters. Then the Ctrl keys for tabs (Ctrl+T,
//! Ctrl+Tab, Ctrl+Shift+Tab) and Ctrl+B handing the explorer the keyboard,
//! and ? showing the keys for the chat and for the explorer. A click on
//! the composer's folded line in Normal mode, or just above it, takes the
//! words typed at once, every key, exactly once.
//! Needs the fake Host.

use std::time::Duration;

use slint::platform::Key;
use slint::{ComponentHandle, Model};

use super::{Stage, app_now, check, control, report, run_stages, shot};
use crate::headless;

fn selected() -> String {
    app_now().engine.borrow().selected_session().to_owned()
}

fn workspaces() -> (usize, String) {
    let app = app_now();
    let engine = app.engine.borrow();
    (engine.panes().workspaces().len(), engine.panes().active_workspace().to_owned())
}

fn panes() -> usize {
    app_now().engine.borrow().panes().pane_count()
}

fn which(window: &crate::AppWindow) -> Vec<String> {
    window.get_vim_which().iter().map(|h| format!("{} {}", h.keys, h.label)).collect()
}

fn help(window: &crate::AppWindow) -> Vec<String> {
    window.global::<crate::DialogsBridge>().get_help_groups().iter().flat_map(|g| g.items.iter().map(|h| format!("{} {}", h.keys, h.label)).collect::<Vec<_>>()).collect()
}

fn clipboard() -> String {
    std::env::var_os("CLARP_TEST_CLIPBOARD").and_then(|p| std::fs::read_to_string(p).ok()).unwrap_or_default()
}

/// Normal mode in the chat, settled: a focus move (Escape, a pane closed)
/// lands a frame after its key, and a command line typed before it would
/// go to the composer.
fn normal(window: &crate::AppWindow, elapsed: Duration) -> bool {
    window.get_vim_mode() == "NORMAL" && window.get_keyboard_mode() == "CHAT" && elapsed >= Duration::from_millis(300)
}

/// The open chat's composer box in the window: (x, y, width, height).
fn composer_box() -> Option<(f32, f32, f32, f32)> {
    element_box(&format!("composer-box:{}", app_now().active_id()))
}

/// An element's box in the window, by its accessible id.
fn element_box(id: &str) -> Option<(f32, f32, f32, f32)> {
    use i_slint_backend_testing::ElementQuery;
    let window = crate::window()?;
    let id = id.to_owned();
    let e = ElementQuery::from_root(&window)
        .match_predicate(move |e| e.accessible_id().is_some_and(|a| a == id.as_str()) && e.size().height > 0.0)
        .find_first()?;
    let (at, size) = (e.absolute_position(), e.size());
    Some((at.x, at.y, size.width, size.height))
}

/// Types a command line's text and Enter.
fn ex(text: &str) {
    headless::press_with(&[Key::Shift], ":");
    headless::type_text(text);
    headless::press(Key::Return);
}

pub fn vim_check(out: String) {
    let (out2, out3, out4, out5) = (out.clone(), out.clone(), out.clone(), out.clone());
    let offset = std::rc::Rc::new(std::cell::Cell::new(0.0f32));
    let (offset2, offset3, offset4) = (offset.clone(), offset.clone(), offset.clone());
    let tabs = std::rc::Rc::new(std::cell::RefCell::new(String::new()));
    let (tabs2, tabs3, tabs4) = (tabs.clone(), tabs.clone(), tabs.clone());
    let (tabs5, tabs6, tabs7) = (tabs.clone(), tabs.clone(), tabs.clone());
    let stages: Vec<Stage> = vec![
        ("ready", Box::new(|app, window, _| {
            let open = app.engine.borrow().conversation("rachel").is_some_and(|c| !c.rows().is_empty());
            if !open || !report().composer_focused {
                return false;
            }
            check(!crate::commands::vim_on(app), "standard mode is active by default");
            crate::with_window(|app, window| {
                crate::look::set_pref(app, window, "interactionmode", "keyboard");
            });
            crate::commands::show_hints(app, window);
            check(crate::commands::vim_on(app), "switching to Keyboard focus mode enables vim mode");
            check(window.get_vim_mode() == "INSERT", &format!("the composer is Insert: {:?}", window.get_vim_mode()));
            let rich = serde_json::json!({"session": "mike", "count": 40});
            check(control("/__control/rich", &rich).is_ok(), "Mike has a long chat");
            headless::press(Key::Escape);
            true
        })),
        ("normal", Box::new(move |_, window, elapsed| {
            if window.get_keyboard_mode() != "CHAT" || elapsed < Duration::from_millis(200) {
                return false;
            }
            check(window.get_vim_mode() == "NORMAL", &format!("Escape is Normal mode: {:?}", window.get_vim_mode()));
            shot(&out, "vim-01-normal");
            // h: the explorer, its cursor on this chat.
            headless::press("h");
            true
        })),
        ("explorer", Box::new(|_, window, _| {
            if !window.get_sidebar_focused() {
                return false;
            }
            check(window.get_sidebar_cursor() == "rachel" && window.get_vim_mode() == "NORMAL", "h goes to the explorer, on the open chat, still Normal");
            headless::press("j");
            true
        })),
        ("explorer j", Box::new(|_, window, _| {
            if window.get_sidebar_cursor() != "mike" {
                return false;
            }
            check(true, "j moves the explorer's cursor");
            headless::press("l");
            true
        })),
        ("opened", Box::new(|_, window, elapsed| {
            let rows = app_now().active_messages().map_or(0, |m| m.row_count());
            if selected() != "mike" || rows < 40 || window.get_keyboard_mode() != "CHAT" || !report().at_end || elapsed < Duration::from_millis(600) {
                return false;
            }
            check(true, "l opens Mike's chat with the keyboard on the chat, no Ctrl");
            headless::type_text("gg");
            true
        })),
        // From the top the offset holds still (at the end it moves as the
        // rows above are measured).
        ("gg", Box::new(move |_, _, elapsed| {
            if report().offset < -2.0 || elapsed < Duration::from_millis(600) {
                return elapsed > Duration::from_secs(4) && {
                    check(false, &format!("gg goes to the top: {}", report().offset));
                    true
                };
            }
            check(true, "gg goes to the top");
            check(crate::vim_view::cursor() == "mike-0", &format!("on the first row: {:?}", crate::vim_view::cursor()));
            offset.set(report().offset);
            headless::type_text("3j");
            true
        })),
        ("3j", Box::new(move |_, _, elapsed| {
            let moved = offset2.get() - report().offset;
            if moved < 110.0 && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(moved >= 110.0, &format!("3j scrolls down (three lines or more as the list settles): {moved}px"));
            offset2.set(report().offset);
            headless::press("d");
            true
        })),
        ("d", Box::new(move |_, _, elapsed| {
            let moved = offset3.get() - report().offset;
            if moved < 150.0 && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(moved >= 150.0, &format!("d scrolls down half a page: {moved}px"));
            offset3.set(report().offset);
            headless::press("u");
            true
        })),
        ("u", Box::new(move |_, _, elapsed| {
            let moved = report().offset - offset4.get();
            if moved < 150.0 && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(moved >= 150.0, &format!("u scrolls back up half a page: {moved}px"));
            headless::press_with(&[Key::Shift], "G");
            true
        })),
        ("G", Box::new(|_, _, elapsed| {
            if !report().at_end && elapsed < Duration::from_secs(2) {
                return false;
            }
            check(report().at_end, "G goes to the latest");
            headless::press("/");
            true
        })),
        ("search line", Box::new(|_, window, _| {
            if window.get_vim_line() != "/" {
                return false;
            }
            check(window.get_vim_mode() == "SEARCH", "/ opens the search line");
            headless::type_text("Table");
            headless::press(Key::Return);
            true
        })),
        ("found", Box::new(|_, window, _| {
            if crate::vim_view::cursor() != "mike-4" {
                return false;
            }
            check(window.get_vim_line().is_empty() && window.get_vim_mode() == "NORMAL", "Enter finds \"Table\" in row 4 and closes the line");
            headless::press("n");
            true
        })),
        ("n", Box::new(|_, _, _| {
            if crate::vim_view::cursor() != "mike-14" {
                return false;
            }
            check(true, "n finds the next match");
            headless::press_with(&[Key::Shift], "N");
            true
        })),
        ("N", Box::new(|_, _, _| {
            if crate::vim_view::cursor() != "mike-4" {
                return false;
            }
            check(true, "N goes back to the one before");
            headless::press("y");
            true
        })),
        ("yank", Box::new(|_, window, _| {
            if !clipboard().starts_with("Table 4") {
                return false;
            }
            check(window.get_vim_message().contains("Copied"), &format!("y copies the message and says so: {:?}", window.get_vim_message()));
            headless::press("]");
            true
        })),
        ("next turn", Box::new(|_, _, _| {
            if crate::vim_view::cursor() != "mike-9" {
                return false;
            }
            check(true, "] goes to the next turn of the user's");
            headless::press("[");
            true
        })),
        ("previous turn", Box::new(|_, _, _| {
            if crate::vim_view::cursor() != "mike-3" {
                return false;
            }
            check(true, "[ goes to the turn before");
            headless::press(" ");
            true
        })),
        ("leader", Box::new(move |_, window, elapsed| {
            if window.get_vim_which().row_count() == 0 || elapsed < Duration::from_millis(200) {
                return false;
            }
            let shown = which(window);
            check(shown.iter().any(|h| h == "w Tabs and panes") && shown.iter().any(|h| h == "s Settings"), &format!("Space shows what may follow: {shown:?}"));
            shot(&out2, "vim-02-which-key");
            headless::press("w");
            true
        })),
        ("leader w", Box::new(|_, window, _| {
            if !which(window).iter().any(|h| h == "v Split right") {
                return false;
            }
            check(window.get_vim_pending() == "Space w", &format!("the panel says what was typed: {:?}", window.get_vim_pending()));
            headless::press("v");
            true
        })),
        ("split", Box::new(|_, window, elapsed| {
            if panes() != 2 || !normal(window, elapsed) {
                return false;
            }
            check(window.get_vim_which().row_count() == 0, "Space w v splits the pane and the panel goes");
            ex("q");
            true
        })),
        (":q", Box::new(|_, window, elapsed| {
            if panes() != 1 || !normal(window, elapsed) {
                return false;
            }
            check(true, ":q closes the pane");
            ex("vs");
            true
        })),
        (":vs", Box::new(|_, window, elapsed| {
            if panes() != 2 {
                return elapsed > Duration::from_secs(4) && {
                    check(false, &format!("vs splits it again (mode {:?}, line {:?}, message {:?}, keyboard {})", window.get_vim_mode(), window.get_vim_line(), window.get_vim_message(), window.get_keyboard_mode()));
                    true
                };
            }
            check(true, ":vs splits it again");
            headless::press(" ");
            headless::press("w");
            headless::press("q");
            true
        })),
        ("closed", Box::new(move |_, window, elapsed| {
            if panes() != 1 || !normal(window, elapsed) {
                return false;
            }
            check(true, "Space w q closes it");
            *tabs.borrow_mut() = workspaces().1;
            ex("tabnew Review");
            true
        })),
        (":tabnew", Box::new(move |app, window, elapsed| {
            let (count, active) = workspaces();
            if count != 2 || active == *tabs2.borrow() || !normal(window, elapsed) {
                return false;
            }
            let named = app.engine.borrow().panes().workspaces().iter().any(|w| w["name"] == "Review");
            check(named, ":tabnew Review opens a tab of that name");
            headless::type_text("gt");
            true
        })),
        ("gt", Box::new(move |_, _, _| {
            if workspaces().1 != *tabs3.borrow() {
                return false;
            }
            check(true, "gt goes to the next tab (round to the first)");
            headless::type_text("g");
            headless::press_with(&[Key::Shift], "T");
            true
        })),
        ("gT", Box::new(move |_, window, elapsed| {
            if workspaces().1 == *tabs4.borrow() || !normal(window, elapsed) {
                return false;
            }
            check(true, "gT goes to the previous tab");
            ex("tabclose");
            true
        })),
        (":tabclose", Box::new(|_, _, _| {
            if workspaces().0 != 1 {
                return false;
            }
            check(true, ":tabclose closes the tab");
            headless::press(" ");
            headless::press("s");
            true
        })),
        ("settings", Box::new(|_, window, _| {
            if window.get_surface() != "settings" {
                return false;
            }
            check(true, "Space s opens the settings");
            headless::press(Key::Escape);
            true
        })),
        ("back", Box::new(|_, window, _| {
            if window.get_surface() != "chats" {
                return false;
            }
            check(true, "Escape goes back to the chats");
            headless::press(Key::Escape);
            true
        })),
        ("normal again", Box::new(|_, window, elapsed| {
            if !normal(window, elapsed) {
                return false;
            }
            headless::press_with(&[Key::Shift], ":");
            headless::type_text("theme hac");
            headless::press(Key::Tab);
            true
        })),
        ("completed", Box::new(move |_, window, _| {
            if window.get_vim_line() != ":theme hacker" {
                return false;
            }
            check(window.get_vim_mode() == "COMMAND", "the command line is its own mode");
            shot(&out3, "vim-03-command-line");
            headless::press(Key::Return);
            true
        })),
        (":theme", Box::new(|app, window, _| {
            if app.engine.borrow().reading_theme() != "hacker" {
                return false;
            }
            check(window.get_vim_line().is_empty(), "Tab completes :theme hac to hacker and Enter applies it");
            headless::press("i");
            true
        })),
        ("insert", Box::new(|_, window, _| {
            if !report().composer_focused {
                return false;
            }
            check(window.get_vim_mode() == "INSERT", "i is Insert in the composer");
            headless::type_text("jk gg:/?");
            true
        })),
        ("typed", Box::new(|app, _, _| {
            if app.active_draft() != "jk gg:/?" {
                return false;
            }
            check(true, "in Insert vim keys type as letters, ? too");
            headless::press(Key::Escape);
            true
        })),
        // ---- ? : the keys that matter where the keyboard is.
        ("help from the chat", Box::new(|_, window, elapsed| {
            if !normal(window, elapsed) {
                return false;
            }
            headless::press_with(&[Key::Shift], "?");
            true
        })),
        ("chat help", Box::new(move |_, window, elapsed| {
            if window.get_overlay() != "help" || elapsed < Duration::from_millis(300) {
                return false;
            }
            let shown = help(window);
            check(window.global::<crate::DialogsBridge>().get_help_title() == "Keys in the chat", &format!("? from the chat shows the chat's keys: {}", window.global::<crate::DialogsBridge>().get_help_title()));
            check(shown.iter().any(|h| h == "y Copy the message") && shown.iter().any(|h| h == "Space Every action (leader)"), &format!("with vim's keys: {shown:?}"));
            check((8..=20).contains(&shown.len()), &format!("a short list: {} keys", shown.len()));
            check(window.global::<crate::DialogsBridge>().get_help_footer().contains("Ctrl+K"), &format!("and where the rest is: {}", window.global::<crate::DialogsBridge>().get_help_footer()));
            shot(&out5, "vim-05-help");
            headless::press_with(&[Key::Shift], "?");
            true
        })),
        ("chat help closed", Box::new(|_, window, elapsed| {
            if !window.get_overlay().is_empty() || !normal(window, elapsed) {
                return false;
            }
            check(true, "? again closes it, the keyboard back on the chat");
            headless::press("h");
            true
        })),
        ("help from the explorer", Box::new(|_, window, elapsed| {
            if !window.get_sidebar_focused() || elapsed < Duration::from_millis(300) {
                return false;
            }
            headless::press_with(&[Key::Shift], "?");
            true
        })),
        ("explorer help", Box::new(|_, window, elapsed| {
            if window.get_overlay() != "help" || elapsed < Duration::from_millis(300) {
                return false;
            }
            let shown = help(window);
            check(window.global::<crate::DialogsBridge>().get_help_title() == "Keys in the explorer" && shown.iter().any(|h| h == "l Open (or unfold)"), &format!("? from the explorer shows the explorer's keys: {shown:?}"));
            headless::press(Key::Escape);
            true
        })),
        ("explorer help closed", Box::new(|_, window, elapsed| {
            if !window.get_overlay().is_empty() || !window.get_sidebar_focused() || elapsed < Duration::from_millis(300) {
                return false;
            }
            check(true, "Esc closes it, the keyboard back in the explorer");
            headless::press("l");
            true
        })),
        // ---- the Ctrl keys for tabs, and Ctrl+B.
        ("ctrl+t", Box::new(|_, window, _| {
            if window.get_vim_mode() != "NORMAL" {
                return false;
            }
            headless::press_with(&[Key::Control], "t");
            true
        })),
        ("new tab", Box::new(|_, _, _| {
            if workspaces().0 != 2 {
                return false;
            }
            check(true, "Ctrl+T opens a new tab");
            true
        })),
        ("ctrl+shift+tab", Box::new(move |_, _, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            *tabs5.borrow_mut() = workspaces().1;
            headless::press_with(&[Key::Control, Key::Shift], Key::Backtab);
            true
        })),
        ("previous tab", Box::new(move |_, _, elapsed| {
            if workspaces().1 == *tabs6.borrow() || elapsed < Duration::from_millis(300) {
                return elapsed > Duration::from_secs(3) && {
                    check(false, "Ctrl+Shift+Tab goes to the other tab");
                    true
                };
            }
            check(true, "Ctrl+Shift+Tab goes to the other tab");
            headless::press_with(&[Key::Control], Key::Tab);
            true
        })),
        ("next tab", Box::new(move |_, _, elapsed| {
            if workspaces().1 != *tabs7.borrow() || elapsed < Duration::from_millis(300) {
                return elapsed > Duration::from_secs(3) && {
                    check(false, "and Ctrl+Tab back");
                    true
                };
            }
            check(true, "and Ctrl+Tab back");
            headless::press_with(&[Key::Control], "w");
            true
        })),
        ("ctrl+w", Box::new(|_, window, _| {
            if workspaces().0 != 1 {
                return false;
            }
            check(true, "Ctrl+W closes the tab from the chat");
            if !window.get_sidebar_visible() {
                headless::press_with(&[Key::Control], "b");
            }
            true
        })),
        ("ctrl+b hides", Box::new(|app, window, _| {
            if !window.get_sidebar_visible() {
                return false;
            }
            app.focus_transcript();
            headless::press_with(&[Key::Control], "b");
            true
        })),
        ("hidden", Box::new(|_, window, _| {
            if window.get_sidebar_visible() {
                return false;
            }
            headless::press_with(&[Key::Control], "b");
            true
        })),
        ("ctrl+b shows", Box::new(|_, window, _| {
            if !window.get_sidebar_visible() || !window.get_sidebar_focused() {
                return false;
            }
            check(window.get_sidebar_cursor() == selected().as_str(), "Ctrl+B shows the explorer with the keyboard on the open chat");
            headless::press_with(&[Key::Control], "b");
            true
        })),
        ("ctrl+b back", Box::new(move |_, window, elapsed| {
            if window.get_sidebar_visible() || window.get_keyboard_mode() != "CHAT" {
                return elapsed > Duration::from_secs(2) && {
                    check(false, &format!("Ctrl+B hiding it gives the chat the keyboard: {}", window.get_keyboard_mode()));
                    true
                };
            }
            if !normal(window, elapsed) {
                return false;
            }
            check(true, "Ctrl+B hiding it gives the chat the keyboard");
            shot(&out4, "vim-04-explorer-hidden");
            // The letters typed in Insert earlier go: an empty composer folds.
            let app = app_now();
            app.set_draft_at(&app.active_id(), "", 0);
            true
        })),
        ("folded", Box::new(|_, window, elapsed| {
            let folded = composer_box().is_some_and(|(_, _, _, h)| h <= 16.5);
            if !folded || !normal(window, elapsed) || !app_now().active_draft().is_empty() {
                return elapsed > Duration::from_secs(3) && {
                    check(false, &format!("an empty composer folds to its line in Normal mode: {:?}", composer_box()));
                    true
                };
            }
            // Normal mode, a click in the chat, then a click on the
            // composer's folded line that misses it by a little (in the chat
            // frame's margin above it) and words typed at once, in one go,
            // before any frame is drawn: each key lands in the draft, none
            // goes to Normal mode (where h, e, l and o move the keyboard).
            let (Some((x, y, w, _)), Some((cx, cy, cw, ch))) = (composer_box(), element_box(&format!("chat:{}", app_now().active_id()))) else {
                check(false, "the chat and the composer's folded line are drawn");
                return true;
            };
            headless::click(cx + cw / 2.0, cy + ch / 2.0);
            check(window.get_vim_mode() == "NORMAL", &format!("a click in the chat leaves Normal mode as it is: {:?}", window.get_vim_mode()));
            headless::click(x + w / 2.0, y - 3.0);
            headless::type_text("hello world");
            true
        })),
        ("typed after the click", Box::new(|_, window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            let draft = app_now().active_draft();
            check(draft == "hello world", &format!("words typed straight after clicking the composer's line in Normal mode all land, once: {draft:?}"));
            check(window.get_vim_mode() == "INSERT" && report().composer_focused, &format!("and the composer is Insert: {:?}", window.get_vim_mode()));
            for _ in 0..draft.chars().count() {
                headless::press(Key::Backspace);
            }
            headless::press(Key::Escape);
            true
        })),
        ("normal again", Box::new(|_, window, elapsed| {
            if !normal(window, elapsed) {
                return false;
            }
            check(app_now().active_draft().is_empty(), "the word is cleared");
            headless::press_with(&[Key::Shift], ":");
            headless::type_text("set novim");
            headless::press(Key::Return);
            true
        })),
        ("novim", Box::new(|app, window, _| {
            if crate::commands::vim_on(app) {
                return false;
            }
            check(window.get_vim_mode().is_empty(), ":set novim turns vim mode off");
            headless::press("j");
            true
        })),
        ("classic", Box::new(|_, window, elapsed| {
            if elapsed < Duration::from_millis(300) {
                return false;
            }
            check(window.get_keyboard_mode() == "CHAT" && window.get_vim_which().row_count() == 0, "with vim off the classic keys are back");
            true
        })),
    ];
    run_stages(stages);
}
