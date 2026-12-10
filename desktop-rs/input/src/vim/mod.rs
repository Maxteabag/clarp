//! Vim mode: the keyboard without Ctrl. Outside a text field the chat and
//! the explorer are in Normal mode, where keys run on their own or in
//! short sequences (`gg`, `zo`, `Space w v`), with a count in front where
//! one makes sense (`3j`). `:` opens a command line (`:vs`, `:tabnew`,
//! `:theme hacker`) and `/` searches the chat. `i`, `a` and `o` go to the
//! composer (Insert), Escape comes back.
//!
//! Sequences are written as Vim writes them: a lowercase letter is the
//! key, an uppercase one is the key with Shift, `<Space>` the space bar.
//! Keys the vim map leaves alone keep the keyboard map's meaning, and the
//! user's own bindings win over both.

use std::sync::OnceLock;

use clarp_core::tr;

/// Where the keyboard is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    Chat,
    Explorer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Chat,
    Explorer,
    Both,
}

struct Entry {
    keys: &'static str,
    action: &'static str,
    label: &'static str,
    place: Place,
}

const fn entry(keys: &'static str, action: &'static str, label: &'static str, place: Place) -> Entry {
    Entry { keys, action, label, place }
}

/// Normal mode's keys.
const NORMAL: &[Entry] = &[
    // i18n: Vim mode, the which-key panel: what the keys "i" do in the chat and the explorer: goes to the composer to type (as vim's insert)
    entry("i", "vim-insert", crate::en::tr!("Insert"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "a" do in the chat and the explorer: goes to the composer to type (as vim's insert)
    entry("a", "vim-insert", crate::en::tr!("Insert"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "o" do in the chat and the explorer: goes to the composer to type (as vim's insert)
    entry("o", "vim-insert", crate::en::tr!("Insert"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys ":" do in the chat and the explorer
    entry(":", "vim-command", crate::en::tr!("Command line"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "g g" do in the chat and the explorer: jumps to the top or bottom
    entry("g g", "vim-top", crate::en::tr!("Top"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "G" do in the chat and the explorer: jumps to the top or bottom
    entry("G", "vim-bottom", crate::en::tr!("Bottom"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "g t" do in the chat and the explorer
    entry("g t", "next-workspace", crate::en::tr!("Next tab"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "g T" do in the chat and the explorer
    entry("g T", "previous-workspace", crate::en::tr!("Previous tab"), Place::Both),
    // The chat.
    // i18n: Vim mode, the which-key panel: what the keys "j" do in the chat: scrolls the chat a line down or up
    entry("j", "vim-down", crate::en::tr!("Down"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "k" do in the chat: scrolls the chat a line down or up
    entry("k", "vim-up", crate::en::tr!("Up"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "d" do in the chat
    entry("d", "vim-half-down", crate::en::tr!("Half page down"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "u" do in the chat
    entry("u", "vim-half-up", crate::en::tr!("Half page up"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "]" do in the chat
    entry("]", "vim-turn-next", crate::en::tr!("Next turn"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "[" do in the chat
    entry("[", "vim-turn-previous", crate::en::tr!("Previous turn"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "/" do in the chat
    entry("/", "vim-search", crate::en::tr!("Search the chat"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "n" do in the chat
    entry("n", "vim-match-next", crate::en::tr!("Next match"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "N" do in the chat
    entry("N", "vim-match-previous", crate::en::tr!("Previous match"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "y" do in the chat
    entry("y", "vim-yank", crate::en::tr!("Copy the message"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "v" do in the chat
    entry("v", "vim-select", crate::en::tr!("Select text, from the message on"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "z o" do in the chat and the explorer (verb): opens the fold (tool activity) under the keyboard
    entry("z o", "vim-fold-open", crate::en::tr!("Open"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "z c" do in the chat and the explorer (verb): folds it (tool activity) again
    entry("z c", "vim-fold-close", crate::en::tr!("Close"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "z a" do in the chat (verb): opens or folds the tool activity
    entry("z a", "vim-fold-toggle", crate::en::tr!("Toggle"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "J" do in the chat
    entry("J", "artifact-next", crate::en::tr!("Next card"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "K" do in the chat (noun): goes to or opens it
    entry("K", "artifact-previous", crate::en::tr!("Cards"), Place::Chat),
    // i18n: Vim mode, the which-key panel: what the keys "h" do in the chat (noun): goes to or opens it
    entry("h", "focus-sidebar", crate::en::tr!("Explorer"), Place::Chat),
    // The explorer.
    // i18n: Vim mode, the which-key panel: what the keys "j" do in the explorer: moves to the next or previous chat in the list
    entry("j", "agent-next", crate::en::tr!("Next"), Place::Explorer),
    // i18n: Vim mode, the which-key panel: what the keys "k" do in the explorer: moves to the next or previous chat in the list
    entry("k", "agent-previous", crate::en::tr!("Previous"), Place::Explorer),
    // i18n: Vim mode, the which-key panel: what the keys "l" do in the explorer (verb): opens the chat under the cursor, or unfolds it
    entry("l", "vim-open", crate::en::tr!("Open"), Place::Explorer),
    // The leader: every action of the window, by a mnemonic.
    // i18n: Vim mode, the which-key panel: what the keys "<Space> <Space>" do in the chat and the explorer (noun): goes to or opens it
    entry("<Space> <Space>", "switcher", crate::en::tr!("Commands"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> :" do in the chat and the explorer
    entry("<Space> :", "vim-command", crate::en::tr!("Command line"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> e" do in the chat and the explorer (noun): goes to or opens it
    entry("<Space> e", "focus-sidebar", crate::en::tr!("Explorer"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> b" do in the chat and the explorer
    entry("<Space> b", "sidebar", crate::en::tr!("Show/hide explorer"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> c" do in the chat and the explorer (noun): goes to or opens it
    entry("<Space> c", "focus-pane", crate::en::tr!("Chat"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> n" do in the chat and the explorer
    entry("<Space> n", "new", crate::en::tr!("New agent"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> N" do in the chat and the explorer
    entry("<Space> N", "new-contact", crate::en::tr!("Start contact"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> s" do in the chat and the explorer (noun): goes to or opens it
    entry("<Space> s", "settings", crate::en::tr!("Settings"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> k" do in the chat and the explorer
    entry("<Space> k", "edit-keymap", crate::en::tr!("Key bindings"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> t" do in the chat and the explorer
    entry("<Space> t", "new-workspace", crate::en::tr!("New tab"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> r" do in the chat and the explorer (noun): goes to or opens it
    entry("<Space> r", "recent-agents", crate::en::tr!("Recent"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> /" do in the chat and the explorer
    entry("<Space> /", "search-messages", crate::en::tr!("Search all chats"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> a" do in the chat and the explorer
    entry("<Space> a", "next-attention", crate::en::tr!("Next attention"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> u" do in the chat and the explorer (noun): goes to or opens it
    entry("<Space> u", "updates", crate::en::tr!("Updates"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> T" do in the chat and the explorer (noun): goes to or opens it
    entry("<Space> T", "teams", crate::en::tr!("Teams"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> p" do in the chat and the explorer
    entry("<Space> p", "agent-profile", crate::en::tr!("Agent profile"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> d" do in the chat and the explorer
    entry("<Space> d", "change-directory", crate::en::tr!("Change directory"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> R" do in the chat and the explorer
    entry("<Space> R", "rename-agent", crate::en::tr!("Rename contact"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> m" do in the chat and the explorer (verb): turns spoken replies off or on
    entry("<Space> m", "mute", crate::en::tr!("Mute"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> x" do in the chat and the explorer
    entry("<Space> x", "stop-agent", crate::en::tr!("Stop agent"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> j" do in the chat and the explorer
    entry("<Space> j", "agent-processes", crate::en::tr!("Jobs and helpers"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> l" do in the chat and the explorer
    entry("<Space> l", "link-hints", crate::en::tr!("Open a link"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> ?" do in the chat and the explorer
    entry("<Space> ?", "shortcut-bar", crate::en::tr!("Show/hide keys"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w n" do in the chat and the explorer
    entry("<Space> w n", "new-workspace", crate::en::tr!("New tab"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w ]" do in the chat and the explorer
    entry("<Space> w ]", "next-workspace", crate::en::tr!("Next tab"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w [" do in the chat and the explorer
    entry("<Space> w [", "previous-workspace", crate::en::tr!("Previous tab"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w c" do in the chat and the explorer
    entry("<Space> w c", "close-workspace", crate::en::tr!("Close tab"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w v" do in the chat and the explorer
    entry("<Space> w v", "split-right", crate::en::tr!("Split right"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w s" do in the chat and the explorer
    entry("<Space> w s", "split-down", crate::en::tr!("Split down"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w q" do in the chat and the explorer
    entry("<Space> w q", "close-pane", crate::en::tr!("Close pane"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w z" do in the chat and the explorer
    entry("<Space> w z", "zoom", crate::en::tr!("Zoom pane"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w =" do in the chat and the explorer
    entry("<Space> w =", "balance", crate::en::tr!("Balance panes"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w h" do in the chat and the explorer
    entry("<Space> w h", "move-left", crate::en::tr!("Left pane"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w j" do in the chat and the explorer
    entry("<Space> w j", "move-down", crate::en::tr!("Lower pane"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w k" do in the chat and the explorer
    entry("<Space> w k", "move-up", crate::en::tr!("Upper pane"), Place::Both),
    // i18n: Vim mode, the which-key panel: what the keys "<Space> w l" do in the chat and the explorer
    entry("<Space> w l", "move-right", crate::en::tr!("Right pane"), Place::Both),
];

/// What the keys before the next one mean, for the which-key panel.
const GROUPS: &[(&str, &str)] = &[
    // i18n: Vim mode, the which-key panel: the group of keys after g (verb, as in "go to")
    ("g", crate::en::tr!("Go")),
    // i18n: Vim mode, the which-key panel: the group of keys after z, which open and fold tool activity (verb)
    ("z", crate::en::tr!("Fold")),
    // i18n: Vim mode, the which-key panel: the group of keys after Space, the leader key (noun, as vim's "leader")
    ("<Space>", crate::en::tr!("Leader")),
    // i18n: Vim mode, the which-key panel: the group of keys after Space w, for workspace tabs and panes
    ("<Space> w", crate::en::tr!("Tabs and panes")),
];

/// The keys a card the keyboard is on keeps (open, choose, stop, walk).
const CARD_KEYS: &[&str] = &["J", "K", "O", "S", "Delete", "Left", "Right", "1", "2", "3", "4", "5", "6", "7", "8", "9"];

/// A Vim key as the keyboard map spells it: `j` is "J", `J` is "Shift+J".
pub fn chord_of(token: &str) -> String {
    match token {
        "<Space>" => "Space".to_owned(),
        "<CR>" => "Return".to_owned(),
        "<Esc>" => "Escape".to_owned(),
        _ => {
            let mut chars = token.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_lowercase() => c.to_ascii_uppercase().to_string(),
                (Some(c), None) if c.is_ascii_uppercase() => format!("Shift+{c}"),
                _ => token.to_owned(),
            }
        }
    }
}

/// A key as Vim writes it, for the which-key panel and the shortcut bar.
pub fn vim_key(chord: &str) -> String {
    match chord.strip_prefix("Shift+") {
        Some(letter) if letter.len() == 1 && letter.chars().all(|c| c.is_ascii_alphabetic()) => letter.to_owned(),
        _ if chord.len() == 1 && chord.chars().all(|c| c.is_ascii_alphabetic()) => chord.to_ascii_lowercase(),
        _ => chord.to_owned(),
    }
}

struct CompiledEntry {
    entry: &'static Entry,
    chords: Vec<String>,
}

fn compiled_normal() -> &'static [CompiledEntry] {
    static COMPILED: OnceLock<Vec<CompiledEntry>> = OnceLock::new();
    COMPILED.get_or_init(|| {
        NORMAL
            .iter()
            .map(|entry| CompiledEntry {
                entry,
                chords: chords(entry.keys),
            })
            .collect()
    })
}

fn chords(keys: &str) -> Vec<String> {
    keys.split(' ').map(chord_of).collect()
}

fn here(place: Place, region: Region) -> bool {
    matches!((place, region), (Place::Both, _) | (Place::Chat, Region::Chat) | (Place::Explorer, Region::Explorer))
}

/// What a key in Normal mode did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The start of a longer sequence (or a count): more keys follow.
    Pending,
    /// Run the action; `count` when one was typed in front.
    Run { action: &'static str, count: Option<u32> },
    /// Not a vim key here: the keyboard map has it.
    Pass,
    /// A sequence was dropped (Escape, or a key that continues nothing).
    Cancelled,
}

/// Normal mode: the keys of a sequence so far and the count in front.
#[derive(Debug, Default)]
pub struct Normal {
    keys: Vec<String>,
    count: Option<u32>,
}

impl Normal {
    /// One key. `on_card`: the keyboard is on an artifact card, whose own
    /// keys it keeps.
    pub fn feed(&mut self, region: Region, chord: &str, on_card: bool) -> Outcome {
        if chord == "Escape" {
            let pending = self.pending();
            self.reset();
            return if pending { Outcome::Cancelled } else { Outcome::Pass };
        }
        if self.keys.is_empty() {
            if on_card && CARD_KEYS.contains(&chord) {
                self.reset();
                return Outcome::Pass;
            }
            // A count: 1 to 9 start it, 0 only goes on with one.
            if let Some(digit) = chord.parse::<u32>().ok().filter(|d| chord.len() == 1 && (*d > 0 || self.count.is_some())) {
                self.count = Some((self.count.unwrap_or(0) * 10 + digit).min(9999));
                return Outcome::Pending;
            }
        }
        let prefix_len = self.keys.len();
        let next_len = prefix_len + 1;
        let mut longer = false;
        let mut exact = None;
        for compiled in compiled_normal() {
            if !here(compiled.entry.place, region) {
                continue;
            }
            let keys = &compiled.chords;
            if keys.len() >= next_len
                && keys[..prefix_len] == self.keys[..]
                && keys[prefix_len] == chord
            {
                if keys.len() == next_len {
                    exact = Some(compiled.entry.action);
                } else {
                    longer = true;
                }
            }
        }
        if longer {
            self.keys.push(chord.to_owned());
            return Outcome::Pending;
        }
        let started = prefix_len > 0;
        let count = self.count;
        self.reset();
        match exact {
            Some(action) => Outcome::Run { action, count },
            None if started => Outcome::Cancelled,
            None => Outcome::Pass,
        }
    }

    /// Whether a sequence or a count is under way.
    pub fn pending(&self) -> bool {
        !self.keys.is_empty() || self.count.is_some()
    }

    /// The keys so far, as Vim writes them ("3", "Space w").
    pub fn typed(&self) -> String {
        let count = self.count.map(|c| c.to_string());
        count.into_iter().chain(self.keys.iter().map(|k| vim_key(k))).collect::<Vec<_>>().join(" ")
    }

    /// The keys that may follow, with what they do: the which-key panel.
    /// The labels are in the app's language.
    pub fn next(&self, region: Region) -> Vec<(String, String)> {
        if self.keys.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<(String, String)> = Vec::new();
        for compiled in compiled_normal() {
            let entry = compiled.entry;
            if !here(entry.place, region) {
                continue;
            }
            let keys = &compiled.chords;
            if keys.len() <= self.keys.len() || !keys.starts_with(&self.keys) {
                continue;
            }
            let key = vim_key(&keys[self.keys.len()]);
            if out.iter().any(|(k, _)| *k == key) {
                continue;
            }
            let label = if keys.len() == self.keys.len() + 1 {
                crate::local(entry.label)
            } else {
                let prefix: Vec<&str> = entry.keys.split(' ').take(self.keys.len() + 1).collect();
                // i18n: Vim mode, the which-key panel: a key that starts more keys whose group has no name
                GROUPS.iter().find(|(g, _)| *g == prefix.join(" ")).map_or_else(|| tr!("More"), |(_, label)| crate::local(label))
            };
            out.push((key, label));
        }
        out
    }

    pub fn reset(&mut self) {
        self.keys.clear();
        self.count = None;
    }
}

/// An ex command, parsed.
#[derive(Debug, Clone, PartialEq)]
pub enum Ex {
    /// One of the keyboard map's actions.
    Run(&'static str),
    /// A new tab (workspace), with a name or none.
    TabNew(String),
    /// Opens the agent whose name starts with this.
    Open(String),
    Theme(String),
    Font(Font),
    /// `:set` and what follows, for the preferences (`pref-set:`).
    Set(String),
    /// Clears the chat search.
    NoHighlight,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Font {
    /// The reading theme's font picker.
    Picker,
    /// Back to the reading theme's own font.
    ThemeDefault,
    /// The chats' zoom: a step larger, smaller, 100%, a percentage.
    Larger,
    Smaller,
    Reset,
    Zoom(f64),
}

/// The preferences `:set` knows, with their other names (Tab offers them
/// with `no` and `=`).
fn preferences() -> impl Iterator<Item = &'static clarp_core::prefs::Spec> {
    clarp_core::prefs::specs().iter()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Run(&'static str),
    TabNew,
    Open,
    Theme,
    Font,
    Set,
    NoHighlight,
}

/// The commands: the whole name, the shortest it may be cut to, and what it
/// does. The first that matches wins, as in Vim (`:s` is not `:settings`).
const COMMANDS: &[(&str, usize, Kind)] = &[
    ("quit", 1, Kind::Run("close-pane")),
    ("close", 3, Kind::Run("close-pane")),
    ("vsplit", 2, Kind::Run("split-right")),
    ("split", 2, Kind::Run("split-down")),
    ("only", 2, Kind::Run("zoom")),
    ("zoom", 4, Kind::Run("zoom")),
    ("balance", 3, Kind::Run("balance")),
    ("tabnew", 6, Kind::TabNew),
    ("tabedit", 4, Kind::TabNew),
    ("tabnext", 4, Kind::Run("next-workspace")),
    ("tabprevious", 4, Kind::Run("previous-workspace")),
    ("tabNext", 4, Kind::Run("previous-workspace")),
    ("tabclose", 4, Kind::Run("close-workspace")),
    ("edit", 1, Kind::Open),
    ("buffer", 1, Kind::Open),
    ("theme", 3, Kind::Theme),
    ("colorscheme", 4, Kind::Theme),
    ("font", 4, Kind::Font),
    ("set", 2, Kind::Set),
    ("settings", 8, Kind::Run("settings")),
    ("keymap", 4, Kind::Run("edit-keymap")),
    ("help", 1, Kind::Run("edit-keymap")),
    ("new", 3, Kind::Run("new")),
    ("explorer", 3, Kind::Run("focus-sidebar")),
    ("recent", 3, Kind::Run("recent-agents")),
    ("updates", 2, Kind::Run("updates")),
    ("teams", 4, Kind::Run("teams")),
    ("commands", 4, Kind::Run("switcher")),
    ("jobs", 3, Kind::Run("agent-processes")),
    ("processes", 4, Kind::Run("agent-processes")),
    ("nohlsearch", 3, Kind::NoHighlight),
];

fn command(word: &str) -> Option<Kind> {
    COMMANDS.iter().find(|(name, _, _)| *name == word).or_else(|| COMMANDS.iter().find(|(name, least, _)| word.len() >= *least && name.starts_with(word))).map(|(_, _, kind)| *kind)
}

fn font(argument: &str) -> Result<Font, String> {
    match argument {
        "" => Ok(Font::Picker),
        "reset" | "default" => Ok(Font::ThemeDefault),
        "+" | "larger" => Ok(Font::Larger),
        "-" | "smaller" => Ok(Font::Smaller),
        "=" | "0" => Ok(Font::Reset),
        other => other.trim_end_matches('%').parse::<f64>().ok().filter(|f| f.is_finite() && *f > 0.0).map(Font::Zoom).ok_or_else(|| {
            // i18n: Vim mode, :font error; {} is what was typed; ":font", "reset", "+", "-", "=" are typed as they are
            tr!("Not a font command: {} (:font picks one; reset, +, -, = or a zoom such as 120)", other)
        }),
    }
}

fn set(argument: &str) -> Result<Ex, String> {
    if argument.is_empty() {
        // i18n: Vim mode, :set without a setting; the examples in brackets are commands typed as they are
        return Err(tr!("Set what? (:set novim, :set fontsize=16, :set theme=night)"));
    }
    match argument.split_once('=').map(|(name, value)| (name.trim(), value.trim())) {
        Some(("theme" | "colorscheme", value)) => Ok(Ex::Theme(value.to_owned())),
        _ => Ok(Ex::Set(argument.to_owned())),
    }
}

/// Parses a command line (without its `:`).
pub fn parse(line: &str) -> Result<Ex, String> {
    let line = line.trim();
    let (word, argument) = line.split_once(char::is_whitespace).map_or((line, ""), |(w, a)| (w, a.trim()));
    let word = word.trim_end_matches('!');
    if word.is_empty() {
        // i18n: Vim mode, the command line was empty
        return Err(tr!("No command"));
    }
    let Some(kind) = command(word) else {
        // i18n: Vim mode, the command line error for an unknown command; {} is the word typed
        return Err(tr!("Not a command: {}", word));
    };
    match kind {
        Kind::Run(action) => Ok(Ex::Run(action)),
        Kind::TabNew => Ok(Ex::TabNew(argument.to_owned())),
        Kind::Open if argument.is_empty() => Ok(Ex::Run("switcher")),
        Kind::Open => Ok(Ex::Open(argument.to_owned())),
        // i18n: Vim mode, :theme without a name; Tab is the key that lists the themes
        Kind::Theme if argument.is_empty() => Err(tr!("Which theme? (Tab lists them)")),
        Kind::Theme => Ok(Ex::Theme(argument.to_owned())),
        Kind::Font => font(argument).map(Ex::Font),
        Kind::Set => set(argument),
        Kind::NoHighlight => Ok(Ex::NoHighlight),
    }
}

/// What Tab offers for a command line: whole lines, the typed one first
/// matched. `agents` and `themes` complete their commands' arguments.
pub fn complete(line: &str, agents: &[String], themes: &[String]) -> Vec<String> {
    let Some((word, argument)) = line.split_once(' ') else {
        let mut names: Vec<String> = Vec::new();
        for (name, _, _) in COMMANDS {
            if name.starts_with(line) && !names.iter().any(|n| n == name) {
                names.push((*name).to_owned());
            }
        }
        return names;
    };
    let argument = argument.trim_start();
    let starts = |candidate: &str| candidate.to_lowercase().starts_with(&argument.to_lowercase());
    let words: Vec<String> = match command(word) {
        Some(Kind::Theme) => themes.iter().filter(|t| starts(t)).cloned().collect(),
        Some(Kind::Open) => agents.iter().filter(|a| starts(a)).cloned().collect(),
        Some(Kind::Font) => ["reset", "+", "-", "="].iter().filter(|f| starts(f)).map(|f| (*f).to_owned()).collect(),
        Some(Kind::Set) => {
            let mut all: Vec<String> = preferences().map(|spec| spec.name.to_owned()).collect();
            all.extend(preferences().filter(|spec| matches!(spec.kind, clarp_core::prefs::Kind::Toggle { .. })).map(|spec| format!("no{}", spec.name)));
            all.extend(themes.iter().map(|t| format!("theme={t}")));
            all.into_iter().filter(|o| starts(o)).collect()
        }
        _ => Vec::new(),
    };
    words.into_iter().map(|w| format!("{word} {w}")).collect()
}

/// The command line (`:`) or the chat search (`/`) while it is open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub kind: char,
    pub text: String,
    /// What Tab offers, and the one shown.
    pub choices: Vec<String>,
    pub chosen: Option<usize>,
}

/// What a key did to the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineOutcome {
    Editing,
    Done(String),
    Cancelled,
}

impl Line {
    pub fn new(kind: char) -> Self {
        Self { kind, text: String::new(), choices: Vec::new(), chosen: None }
    }

    /// One key: `text` is what it types. `complete` gives Tab's choices.
    pub fn key(&mut self, chord: &str, text: &str, complete: impl Fn(&str) -> Vec<String>) -> LineOutcome {
        match chord {
            "Escape" => return LineOutcome::Cancelled,
            "Return" => return LineOutcome::Done(self.text.clone()),
            "Backspace" if self.text.is_empty() => return LineOutcome::Cancelled,
            "Backspace" => {
                self.text.pop();
                self.choices.clear();
                self.chosen = None;
            }
            "Tab" | "Shift+Tab" => {
                if self.choices.is_empty() {
                    self.choices = complete(&self.text);
                    self.chosen = None;
                }
                let count = self.choices.len();
                if count > 0 {
                    let next = match (self.chosen, chord == "Tab") {
                        (None, true) => 0,
                        (None, false) => count - 1,
                        (Some(i), true) => (i + 1) % count,
                        (Some(i), false) => (i + count - 1) % count,
                    };
                    self.chosen = Some(next);
                    self.text = self.choices[next].clone();
                }
            }
            _ if chord.starts_with("Ctrl+") || chord.contains("Alt+") => {}
            _ => {
                let mut chars = text.chars();
                if let (Some(c), None) = (chars.next(), chars.next())
                    && !c.is_control()
                {
                    self.text.push(c);
                    self.choices.clear();
                    self.chosen = None;
                }
            }
        }
        LineOutcome::Editing
    }
}

/// The row a search for `pattern` finds after `from` (before it, going
/// back), round the end; smart case: a capital letter matches case.
pub fn find(texts: &[String], pattern: &str, from: Option<usize>, forward: bool) -> Option<usize> {
    let count = texts.len();
    if pattern.is_empty() || count == 0 {
        return None;
    }
    let exact = pattern.chars().any(char::is_uppercase);
    let lower = pattern.to_lowercase();
    let matches = |text: &String| if exact { text.contains(pattern) } else { text.to_lowercase().contains(&lower) };
    let start = match (from, forward) {
        (Some(i), true) => i + 1,
        (Some(i), false) => i + count - 1,
        (None, true) => 0,
        (None, false) => count - 1,
    };
    (0..count).map(|step| if forward { (start + step) % count } else { (start + count * 2 - step) % count }).find(|i| matches(&texts[*i]))
}

/// The turn (a row of the user's) after `from`, or before it going back.
pub fn turn(authors: &[String], from: Option<usize>, forward: bool) -> Option<usize> {
    let user = |i: &usize| authors[*i] == "user";
    match (from, forward) {
        (Some(at), true) => (at + 1..authors.len()).find(user),
        (Some(at), false) => (0..at.min(authors.len())).rev().find(user),
        (None, true) => (0..authors.len()).find(user),
        (None, false) => (0..authors.len()).rev().find(user),
    }
}

#[cfg(test)]
mod tests;
