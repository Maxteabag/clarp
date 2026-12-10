use std::sync::OnceLock;

use super::{CHAT, COLOURS, FONT_OVERRIDES_KEY, Kind, LAYOUT, Scope, Spec, THEME_KEY, TYPOGRAPHY, en};

pub(super) const fn toggle(default: bool) -> Kind {
    Kind::Toggle { default, inverted: false }
}
pub(super) const fn number(default: f64, min: f64, max: f64, step: f64, unit: &'static str) -> Kind {
    Kind::Number { default, min, max, step, unit, zero: None }
}
pub(super) const G: Scope = Scope::Global;

pub(super) const WEIGHTS: &[(&str, &str)] = &[
    // i18n: Settings > Text weight, an option (adjective): a font weight
    ("300", en::tr!("Light")),
    // i18n: Settings > Text weight, an option (adjective): a font weight
    ("400", en::tr!("Regular")),
    // i18n: Settings > Text weight, an option (adjective): a font weight
    ("500", en::tr!("Medium")),
    // i18n: Settings > Text weight, an option (adjective): a font weight
    ("600", en::tr!("Semibold")),
];
pub(super) const DENSITIES: &[(&str, &str)] = &[
    // i18n: Settings > Density, an option (adjective): how tightly rows are spaced
    ("compact", en::tr!("Compact")),
    // i18n: Settings > Density, an option (adjective): how tightly rows are spaced
    ("comfortable", en::tr!("Comfortable")),
    // i18n: Settings > Density, an option (adjective): how tightly rows are spaced
    ("spacious", en::tr!("Spacious")),
];
pub(super) const CLOCKS: &[(&str, &str)] = &[
    // i18n: Settings > Time format, an option: how times are written; keep the example time as it is
    ("12h", en::tr!("12-hour (6:10 PM)")),
    // i18n: Settings > Time format, an option: how times are written; keep the example time as it is
    ("24h", en::tr!("24-hour (18:10)")),
];
pub(super) const ACTIVITY: &[(&str, &str)] = &[
    // i18n: Settings > Tool activity, an option: how tool calls show in the chat
    ("grouped", en::tr!("Grouped")),
    // i18n: Settings > Tool activity, an option: how tool calls show in the chat
    ("visible", en::tr!("Always visible")),
    // i18n: Settings > Tool activity, an option: how tool calls show in the chat
    ("group-old", en::tr!("Group old")),
    // i18n: Settings > Tool activity, an option: how tool calls show in the chat
    ("hide-when-done", en::tr!("Hide when done")),
];
pub(super) const DETAIL: &[(&str, &str)] = &[
    // i18n: Settings > Tool detail, an option: how much detail tool explanations have
    ("raw", en::tr!("Raw (no AI)")),
    // i18n: Settings > Tool detail, an option: how much detail tool explanations have
    ("brief", en::tr!("Brief")),
    // i18n: Settings > Tool detail, an option: how much detail tool explanations have
    ("plain", en::tr!("Plain English")),
    // i18n: Settings > Tool detail, an option: how much detail tool explanations have
    ("explained", en::tr!("Explained")),
    // i18n: Settings > Tool detail, an option: how much detail tool explanations have
    ("teaching", en::tr!("Teaching")),
];
pub(super) const LINKS: &[(&str, &str)] = &[
    // i18n: Settings > Opening links, an option (an action, verb phrase): what clicking a link does
    ("browser", en::tr!("Open in the browser")),
    // i18n: Settings > Opening links, an option (an action, verb phrase): what clicking a link does
    ("copy", en::tr!("Copy the address")),
];
pub(super) const CREDENTIAL_BACKENDS: &[(&str, &str)] = &[
    // i18n: Settings > Credential store, an option (noun): where device tokens are kept; 0600 is a file permission, keep it
    ("keyring", en::tr!("OS keyring")),
    // i18n: Settings > Credential store, an option (noun): where device tokens are kept; 0600 is a file permission, keep it
    ("file", en::tr!("Private file (0600)")),
    // i18n: Settings > Credential store, an option (noun): where device tokens are kept; 0600 is a file permission, keep it
    ("command", en::tr!("Custom command")),
];
/// The avatar view's sizes (slint-app `avatar_view::CHOICES`).
pub(super) const AVATARS: &[(&str, &str)] = &[
    // i18n: Settings > Agent picture size, an option: the size's name and its size in pixels
    ("small", en::tr!("Small · 36 px")),
    // i18n: Settings > Agent picture size, an option: the size's name and its size in pixels
    ("medium", en::tr!("Medium · 44 px")),
    // i18n: Settings > Agent picture size, an option: the size's name and its size in pixels
    ("large", en::tr!("Large · 52 px")),
];
pub(super) const SCROLLBARS: &[(&str, &str)] = &[
    // i18n: Settings > Scrollbar, an option: when scroll bars show
    ("auto", en::tr!("When scrollable")),
    // i18n: Settings > Scrollbar, an option: when scroll bars show
    ("always", en::tr!("Always")),
    // i18n: Settings > Scrollbar, an option: when scroll bars show
    ("never", en::tr!("Never")),
];
pub(super) const IN_PANEL_WEBVIEW_MODES: &[(&str, &str)] = &[
    // i18n: Settings > In-panel HTML preview, an option: enabled in Standard mode, disabled in Keyboard focus mode
    ("auto", en::tr!("Auto (Standard mode)")),
    // i18n: Settings > In-panel HTML preview, an option: always enabled
    ("on", en::tr!("On")),
    // i18n: Settings > In-panel HTML preview, an option: always disabled (open in browser)
    ("off", en::tr!("Off")),
];
pub(super) const ATTENTION_NUMBERS_MODES: &[(&str, &str)] = &[
    // i18n: Settings > Attention queue numbers, an option: shown in Keyboard focus mode, hidden in Standard mode
    ("auto", en::tr!("Auto (Keyboard focus)")),
    // i18n: Settings > Attention queue numbers, an option: always shown in both modes
    ("on", en::tr!("On")),
    // i18n: Settings > Attention queue numbers, an option: always hidden in both modes
    ("off", en::tr!("Off")),
];
pub(super) const INTERACTION_MODES: &[(&str, &str)] = &[
    // i18n: Settings > Interaction mode, an option: conventional desktop UI with direct typing
    ("standard", en::tr!("Standard")),
    // i18n: Settings > Interaction mode, an option: modal keyboard-driven UI with Esc/Insert navigation
    ("keyboard", en::tr!("Keyboard focus")),
];
pub(super) const MODULE_PRESETS: &[(&str, &str)] = &[
    // i18n: Settings > Feature preset, an option: Chats, Settings, Core, Updates and Notifications
    ("standard", en::tr!("Standard (Chats + Updates)")),
    // i18n: Settings > Feature preset, an option: lightest footprint with Chats, Settings and Core only
    ("minimal", en::tr!("Minimal (Chats Only)")),
    // i18n: Settings > Feature preset, an option: all desktop feature modules enabled
    ("full", en::tr!("Full")),
];

const SPECS_A: &[Spec] = &[
    // ---- typography
    Spec {
        name: "fontsize",
        key: FONT_OVERRIDES_KEY,
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Size of message text in the chat, for the current reading theme
        label: en::tr!("Font size"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Font size” saying what it does.
        description: en::tr!("Size of message text in the chat, for the current reading theme"),
        aliases: &["text size", "bigger", "smaller", "larger", "font-size", "body size", "reading size", "type size"],
        section: TYPOGRAPHY,
        kind: Kind::Number { default: 15.0, min: 9.0, max: 40.0, step: 1.0, unit: "px", zero: None },
        scope: Scope::Theme { field: "size" },
    },
    Spec {
        name: "chromesize",
        key: "typography/chromeScale",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Size of labels, lists, titles and bars around the chat, relative to normal
        label: en::tr!("Interface label size"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Interface label size” saying what it does.
        description: en::tr!("Size of labels, lists, titles and bars around the chat, relative to normal"),
        aliases: &["ui text", "chrome text", "label size", "menu text", "sidebar text", "small text"],
        section: TYPOGRAPHY,
        kind: number(100.0, 70.0, 180.0, 5.0, "%"),
        scope: G,
    },
    Spec {
        name: "codefont",
        key: "typography/codeFamily",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Font family for code blocks, commands and tool output
        label: en::tr!("Code font"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Code font” saying what it does.
        description: en::tr!("Font family for code blocks, commands and tool output"),
        aliases: &["monospace", "mono font", "code typeface", "terminal font", "fixed width"],
        section: TYPOGRAPHY,
        kind: Kind::Text { default: "JetBrains Mono" },
        scope: G,
    },
    Spec {
        name: "codesize",
        key: "typography/codeScale",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Size of code blocks relative to the message text
        label: en::tr!("Code size"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Code size” saying what it does.
        description: en::tr!("Size of code blocks relative to the message text"),
        aliases: &["code text size", "monospace size", "snippet size", "code zoom"],
        section: TYPOGRAPHY,
        kind: number(90.0, 60.0, 150.0, 5.0, "%"),
        scope: G,
    },
    Spec {
        name: "paragraphspacing",
        key: "typography/paragraphSpacing",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Space between paragraphs, lists, code and headings in a message (lines inside a paragraph keep the font's own spacing)
        label: en::tr!("Paragraph spacing"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Paragraph spacing” saying what it does.
        description: en::tr!("Space between paragraphs, lists, code and headings in a message (lines inside a paragraph keep the font's own spacing)"),
        aliases: &["line spacing", "linespacing", "line height", "leading", "block spacing", "paragraph gap"],
        section: TYPOGRAPHY,
        kind: number(8.0, 0.0, 40.0, 2.0, "px"),
        scope: G,
    },
    Spec {
        name: "headingscale",
        key: "typography/headingScale",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Size of a message's top-level headings relative to its text (smaller headings follow)
        label: en::tr!("Heading size"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Heading size” saying what it does.
        description: en::tr!("Size of a message's top-level headings relative to its text (smaller headings follow)"),
        aliases: &["heading scale", "title size", "h1", "headline size", "header size"],
        section: TYPOGRAPHY,
        kind: number(140.0, 100.0, 250.0, 10.0, "%"),
        scope: G,
    },
    Spec {
        name: "measure",
        key: "typography/measure",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Longest line of message text, in characters; 0 uses the pane's full width
        label: en::tr!("Line length"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Line length” saying what it does.
        description: en::tr!("Longest line of message text, in characters; 0 uses the pane's full width"),
        aliases: &["measure", "column width", "text width", "max width", "reading width", "characters per line"],
        section: TYPOGRAPHY,
        kind: Kind::Number { default: 0.0, min: 40.0, max: 240.0, step: 10.0, unit: "ch", zero: Some(en::tr!("Full width")) }, // i18n: Settings > Line length, the value shown for 0: lines use the pane's full width
        scope: G,
    },
    Spec {
        name: "fontweight",
        key: "typography/weight",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Default weight of interface text without its own weight (Slint's rich message text keeps the face's regular weight)
        label: en::tr!("Text weight"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Text weight” saying what it does.
        description: en::tr!("Default weight of interface text without its own weight (Slint's rich message text keeps the face's regular weight)"),
        aliases: &["font weight", "boldness", "bold", "light", "thickness", "heaviness"],
        section: TYPOGRAPHY,
        kind: Kind::Choice { default: "400", options: WEIGHTS, indexed: false },
        scope: G,
    },
    // ---- layout
    Spec {
        name: "uiscale",
        key: "appearance/uiScale",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Scale of the whole window, text, icons and spacing alike (Ctrl+= / Ctrl+-)
        label: en::tr!("Interface scale"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Interface scale” saying what it does.
        description: en::tr!("Scale of the whole window, text, icons and spacing alike (Ctrl+= / Ctrl+-)"),
        aliases: &["ui scale", "scale", "dpi", "window size", "interface size", "larger interface", "smaller interface"],
        section: LAYOUT,
        kind: number(1.15, 0.5, 3.0, 0.05, "×"),
        scope: G,
    },
    Spec {
        name: "density",
        key: "layout/density",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: How much padding rows and lists get: compact fits more, spacious breathes
        label: en::tr!("Density"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Density” saying what it does.
        description: en::tr!("How much padding rows and lists get: compact fits more, spacious breathes"),
        aliases: &["compact", "padding", "row padding", "spacing", "tight", "roomy", "comfortable"],
        section: LAYOUT,
        kind: Kind::Choice { default: "comfortable", options: DENSITIES, indexed: false },
        scope: G,
    },
    Spec {
        name: "explorerwidth",
        key: "layout/explorerWidth",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Width of the chat list on the left, when it shows names and previews
        label: en::tr!("Explorer width"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Explorer width” saying what it does.
        description: en::tr!("Width of the chat list on the left, when it shows names and previews"),
        aliases: &["sidebar width", "chat list width", "left panel width", "agents list width", "navigator width"],
        section: LAYOUT,
        kind: number(260.0, 180.0, 720.0, 20.0, "px"),
        scope: G,
    },
    Spec {
        name: "compactexplorer",
        key: "explorer/compact",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Show only each agent's avatar and name in the chat list
        label: en::tr!("Compact explorer"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Compact explorer” saying what it does.
        description: en::tr!("Show only each agent's avatar and name in the chat list"),
        aliases: &["slim sidebar", "narrow sidebar", "names only", "compact sidebar", "collapse previews"],
        section: LAYOUT,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "avatarsize",
        key: "appearance/avatarSize",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Size of the agents' portraits in the explorer, compact rows and cards
        label: en::tr!("Agent picture size"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Agent picture size” saying what it does.
        description: en::tr!("Size of the agents' portraits in the explorer, compact rows and cards"),
        aliases: &["avatar size", "portrait size", "picture size", "profile picture", "face size", "photo"],
        section: LAYOUT,
        kind: Kind::Choice { default: "medium", options: AVATARS, indexed: false },
        scope: G,
    },
    Spec {
        name: "bubblewidth",
        key: "layout/bubbleWidth",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Widest your own messages get, as a share of the chat's width
        label: en::tr!("Bubble width"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Bubble width” saying what it does.
        description: en::tr!("Widest your own messages get, as a share of the chat's width"),
        aliases: &["message width", "user bubble", "my messages width", "balloon width"],
        section: LAYOUT,
        kind: number(75.0, 30.0, 100.0, 5.0, "%"),
        scope: G,
    },
    Spec {
        name: "messagespacing",
        key: "layout/messageSpacing",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Space between one message and the next
        label: en::tr!("Message spacing"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Message spacing” saying what it does.
        description: en::tr!("Space between one message and the next"),
        aliases: &["message gap", "row spacing", "gap between messages", "message padding", "vertical spacing"],
        section: LAYOUT,
        kind: number(14.0, 0.0, 48.0, 2.0, "px"),
        scope: G,
    },
    Spec {
        name: "panegap",
        key: "layout/paneGap",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Space between split panes
        label: en::tr!("Pane gap"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Pane gap” saying what it does.
        description: en::tr!("Space between split panes"),
        aliases: &["split gap", "gutter", "pane spacing", "gap between panes", "split spacing"],
        section: LAYOUT,
        kind: number(4.0, 0.0, 32.0, 1.0, "px"),
        scope: G,
    },
    Spec {
        name: "borderwidth",
        key: "layout/borderWidth",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Thickness of the outline around panes that do not have the keyboard
        label: en::tr!("Border thickness"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Border thickness” saying what it does.
        description: en::tr!("Thickness of the outline around panes that do not have the keyboard"),
        aliases: &["border", "outline", "frame width", "stroke", "line thickness", "unfocused border"],
        section: LAYOUT,
        kind: number(1.5, 0.0, 6.0, 0.5, "px"),
        scope: G,
    },
    Spec {
        name: "focusborderwidth",
        key: "layout/focusBorderWidth",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Thickness of the outline around the pane that has the keyboard
        label: en::tr!("Focused border thickness"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Focused border thickness” saying what it does.
        description: en::tr!("Thickness of the outline around the pane that has the keyboard"),
        aliases: &["focus ring", "active border", "focused outline", "focus width", "keyboard outline"],
        section: LAYOUT,
        kind: number(2.5, 0.5, 8.0, 0.5, "px"),
        scope: G,
    },
    Spec {
        name: "radius",
        key: "layout/radius",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Roundness of pane outlines, bubbles and cards; 0 is square
        label: en::tr!("Corner radius"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Corner radius” saying what it does.
        description: en::tr!("Roundness of pane outlines, bubbles and cards; 0 is square"),
        aliases: &["rounding", "rounded corners", "border radius", "corners", "roundness"],
        section: LAYOUT,
        kind: number(6.0, 0.0, 20.0, 1.0, "px"),
        scope: G,
    },
    Spec {
        name: "scrollbarwidth",
        key: "layout/scrollbarWidth",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Thickness of the chat's scrollbar thumb (it doubles under the pointer)
        label: en::tr!("Scrollbar width"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Scrollbar width” saying what it does.
        description: en::tr!("Thickness of the chat's scrollbar thumb (it doubles under the pointer)"),
        aliases: &["scroll bar", "scroller", "thumb width", "scroll thumb"],
        section: LAYOUT,
        kind: number(3.0, 1.0, 16.0, 1.0, "px"),
        scope: G,
    },
    Spec {
        name: "scrollbar",
        key: "layout/scrollbar",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: When the chat shows its scrollbar
        label: en::tr!("Scrollbar"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Scrollbar” saying what it does.
        description: en::tr!("When the chat shows its scrollbar"),
        aliases: &["show scrollbar", "hide scrollbar", "scroll bar visibility", "scroller"],
        section: LAYOUT,
        kind: Kind::Choice { default: "auto", options: SCROLLBARS, indexed: false },
        scope: G,
    },
    Spec {
        name: "navrail",
        key: "appearance/navRail",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: The icon rail on the far left (Chats, Updates, Teams, Settings)
        label: en::tr!("Activity bar"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Activity bar” saying what it does.
        description: en::tr!("The icon rail on the far left (Chats, Updates, Teams, Settings)"),
        aliases: &["navigation rail", "nav rail", "left bar", "icons", "rail", "activity bar", "hide", "show", "toggle"],
        section: LAYOUT,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "workspacebar",
        key: "appearance/workspaceBar",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: The strip of workspace tabs across the top
        label: en::tr!("Workspace bar"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Workspace bar” saying what it does.
        description: en::tr!("The strip of workspace tabs across the top"),
        aliases: &["workspaces", "tabs", "top strip", "tab bar", "hide", "show"],
        section: LAYOUT,
        kind: toggle(true),
        scope: G,
    },
    Spec {
        name: "shortcutbar",
        key: "appearance/shortcutsVisible",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: The bar along the bottom with the keys that work where the keyboard is, and the connection
        label: en::tr!("Shortcut bar"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Shortcut bar” saying what it does.
        description: en::tr!("The bar along the bottom with the keys that work where the keyboard is, and the connection"),
        aliases: &["key hints", "keybindings bar", "status line", "status bar", "footer", "hints", "hide", "show"],
        section: LAYOUT,
        kind: toggle(true),
        scope: G,
    },
    Spec {
        name: "minimalui",
        key: "appearance/minimalUi",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Hide the chrome around the chat: titles, frames and bars
        label: en::tr!("Minimal UI"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Minimal UI” saying what it does.
        description: en::tr!("Hide the chrome around the chat: titles, frames and bars"),
        aliases: &["zen mode", "distraction free", "focus mode", "clean", "hide chrome"],
        section: LAYOUT,
        kind: toggle(false),
        scope: G,
    },
    // ---- chat
    Spec {
        name: "timestamps",
        key: "conversation/timestampsVisible",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Show the time under each message
        label: en::tr!("Timestamps"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Timestamps” saying what it does.
        description: en::tr!("Show the time under each message"),
        aliases: &["times", "dates", "message time", "clock", "show time"],
        section: CHAT,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "chatzoom",
        key: "conversation/chatZoom",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Scale chat text, cards and spacing.
        label: en::tr!("Chat zoom"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Chat zoom” saying what it does.
        description: en::tr!("Scale chat text, cards and spacing."),
        aliases: &["zoom", "zoom in", "zoom out", "magnify", "bigger", "smaller", "text size", "chat size", "message size", "enlarge"],
        section: CHAT,
        kind: number(100.0, 60.0, 250.0, 10.0, "%"),
        scope: G,
    },
    Spec {
        name: "timeformat",
        key: "conversation/clock",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: 12- or 24-hour clock for message and chat-list times
        label: en::tr!("Time format"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Time format” saying what it does.
        description: en::tr!("12- or 24-hour clock for message and chat-list times"),
        aliases: &["clock", "24 hour", "12 hour", "am pm", "military time", "time style"],
        section: CHAT,
        kind: Kind::Choice { default: "12h", options: CLOCKS, indexed: false },
        scope: G,
    },
    Spec {
        name: "foldprompts",
        key: "conversation/foldAgentPrompts",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Show prompts from other agents as one line until opened
        label: en::tr!("Fold agent prompts"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Fold agent prompts” saying what it does.
        description: en::tr!("Show prompts from other agents as one line until opened"),
        aliases: &["collapse prompts", "agent prompts folded", "fold handoffs", "expand prompts", "collapse"],
        section: CHAT,
        kind: toggle(true),
        scope: G,
    },
    Spec {
        name: "toolactivity",
        key: "conversation/activityDisplayMode",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: How tool calls show: one work row per turn, always visible, only old ones grouped, or the work row only while the turn runs
        label: en::tr!("Tool activity"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Tool activity” saying what it does.
        description: en::tr!("How tool calls show: one work row per turn, always visible, only old ones grouped, or the work row only while the turn runs"),
        aliases: &["tool calls", "worked for", "fold tools", "collapse tools", "expand tools", "grouping", "hide tools", "no tools", "hide when done", "quiet chat"],
        section: CHAT,
        kind: Kind::Choice { default: "grouped", options: ACTIVITY, indexed: true },
        scope: G,
    },
    Spec {
        name: "tooldetail",
        key: "experiments/toolDetailLevel",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: How tool rows are explained: raw commands, or plain English at several depths (uses AI)
        label: en::tr!("Tool detail"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Tool detail” saying what it does.
        description: en::tr!("How tool rows are explained: raw commands, or plain English at several depths (uses AI)"),
        aliases: &["narration", "explanations", "plain english", "tool rows detail", "audience"],
        section: CHAT,
        kind: Kind::Choice { default: "brief", options: DETAIL, indexed: true },
        scope: G,
    },
    Spec {
        name: "showwhenready",
        key: "conversation/showWhenReady",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Show an answer once it is complete instead of as it streams
        label: en::tr!("Show when ready"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Show when ready” saying what it does.
        description: en::tr!("Show an answer once it is complete instead of as it streams"),
        aliases: &["streaming", "typing", "wait for answer", "no streaming"],
        section: CHAT,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "readingtheme",
        key: THEME_KEY,
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: The colours and font the chat is drawn in
        label: en::tr!("Reading theme"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Reading theme” saying what it does.
        description: en::tr!("The colours and font the chat is drawn in"),
        aliases: &["theme", "colour scheme", "color scheme", "dark mode", "light mode", "appearance", "skin"],
        section: COLOURS,
        kind: Kind::Choice { default: "studio-dark", options: &[], indexed: false },
        scope: G,
    },
];

pub fn specs() -> &'static [Spec] {
    static ALL: OnceLock<Vec<Spec>> = OnceLock::new();
    ALL.get_or_init(|| {
        let mut out = Vec::with_capacity(SPECS_A.len() + super::specs_extra::SPECS_B.len());
        out.extend_from_slice(SPECS_A);
        out.extend_from_slice(super::specs_extra::SPECS_B);
        out
    })
}
