use super::{
    ATTENTION_NUMBERS_KEY, BEHAVIOUR, CHAT, COLOR_OVERRIDES_KEY, COLOURS, FONT_OVERRIDES_KEY,
    IN_PANEL_WEBVIEW_KEY, INTERACTION_MODE_KEY, Kind, LAYOUT, MODULE_PRESET_KEY, NOTIFICATIONS,
    Scope, Spec, THEME_KEY, TYPOGRAPHY, VIM_KEY, en,
};

const fn toggle(default: bool) -> Kind {
    Kind::Toggle { default, inverted: false }
}
const fn number(default: f64, min: f64, max: f64, step: f64, unit: &'static str) -> Kind {
    Kind::Number { default, min, max, step, unit, zero: None }
}
const G: Scope = Scope::Global;

const WEIGHTS: &[(&str, &str)] = &[
    // i18n: Settings > Text weight, an option (adjective): a font weight
    ("300", en::tr!("Light")),
    // i18n: Settings > Text weight, an option (adjective): a font weight
    ("400", en::tr!("Regular")),
    // i18n: Settings > Text weight, an option (adjective): a font weight
    ("500", en::tr!("Medium")),
    // i18n: Settings > Text weight, an option (adjective): a font weight
    ("600", en::tr!("Semibold")),
];
const DENSITIES: &[(&str, &str)] = &[
    // i18n: Settings > Density, an option (adjective): how tightly rows are spaced
    ("compact", en::tr!("Compact")),
    // i18n: Settings > Density, an option (adjective): how tightly rows are spaced
    ("comfortable", en::tr!("Comfortable")),
    // i18n: Settings > Density, an option (adjective): how tightly rows are spaced
    ("spacious", en::tr!("Spacious")),
];
const CLOCKS: &[(&str, &str)] = &[
    // i18n: Settings > Time format, an option: how times are written; keep the example time as it is
    ("12h", en::tr!("12-hour (6:10 PM)")),
    // i18n: Settings > Time format, an option: how times are written; keep the example time as it is
    ("24h", en::tr!("24-hour (18:10)")),
];
const ACTIVITY: &[(&str, &str)] = &[
    // i18n: Settings > Tool activity, an option: how tool calls show in the chat
    ("grouped", en::tr!("Grouped")),
    // i18n: Settings > Tool activity, an option: how tool calls show in the chat
    ("visible", en::tr!("Always visible")),
    // i18n: Settings > Tool activity, an option: how tool calls show in the chat
    ("group-old", en::tr!("Group old")),
    // i18n: Settings > Tool activity, an option: how tool calls show in the chat
    ("hide-when-done", en::tr!("Hide when done")),
];
const DETAIL: &[(&str, &str)] = &[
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
const LINKS: &[(&str, &str)] = &[
    // i18n: Settings > Opening links, an option (an action, verb phrase): what clicking a link does
    ("browser", en::tr!("Open in the browser")),
    // i18n: Settings > Opening links, an option (an action, verb phrase): what clicking a link does
    ("copy", en::tr!("Copy the address")),
];
const CREDENTIAL_BACKENDS: &[(&str, &str)] = &[
    // i18n: Settings > Credential store, an option (noun): where device tokens are kept; 0600 is a file permission, keep it
    ("keyring", en::tr!("OS keyring")),
    // i18n: Settings > Credential store, an option (noun): where device tokens are kept; 0600 is a file permission, keep it
    ("file", en::tr!("Private file (0600)")),
    // i18n: Settings > Credential store, an option (noun): where device tokens are kept; 0600 is a file permission, keep it
    ("command", en::tr!("Custom command")),
];
/// The avatar view's sizes (slint-app `avatar_view::CHOICES`).
const AVATARS: &[(&str, &str)] = &[
    // i18n: Settings > Agent picture size, an option: the size's name and its size in pixels
    ("small", en::tr!("Small · 36 px")),
    // i18n: Settings > Agent picture size, an option: the size's name and its size in pixels
    ("medium", en::tr!("Medium · 44 px")),
    // i18n: Settings > Agent picture size, an option: the size's name and its size in pixels
    ("large", en::tr!("Large · 52 px")),
];
const SCROLLBARS: &[(&str, &str)] = &[
    // i18n: Settings > Scrollbar, an option: when scroll bars show
    ("auto", en::tr!("When scrollable")),
    // i18n: Settings > Scrollbar, an option: when scroll bars show
    ("always", en::tr!("Always")),
    // i18n: Settings > Scrollbar, an option: when scroll bars show
    ("never", en::tr!("Never")),
];
const IN_PANEL_WEBVIEW_MODES: &[(&str, &str)] = &[
    // i18n: Settings > In-panel HTML preview, an option: enabled in Standard mode, disabled in Keyboard focus mode
    ("auto", en::tr!("Auto (Standard mode)")),
    // i18n: Settings > In-panel HTML preview, an option: always enabled
    ("on", en::tr!("On")),
    // i18n: Settings > In-panel HTML preview, an option: always disabled (open in browser)
    ("off", en::tr!("Off")),
];
const ATTENTION_NUMBERS_MODES: &[(&str, &str)] = &[
    // i18n: Settings > Attention queue numbers, an option: shown in Keyboard focus mode, hidden in Standard mode
    ("auto", en::tr!("Auto (Keyboard focus)")),
    // i18n: Settings > Attention queue numbers, an option: always shown in both modes
    ("on", en::tr!("On")),
    // i18n: Settings > Attention queue numbers, an option: always hidden in both modes
    ("off", en::tr!("Off")),
];
const INTERACTION_MODES: &[(&str, &str)] = &[
    // i18n: Settings > Interaction mode, an option: conventional desktop UI with direct typing
    ("standard", en::tr!("Standard")),
    // i18n: Settings > Interaction mode, an option: modal keyboard-driven UI with Esc/Insert navigation
    ("keyboard", en::tr!("Keyboard focus")),
];
const MODULE_PRESETS: &[(&str, &str)] = &[
    // i18n: Settings > Feature preset, an option: Chats, Settings, Core, Updates and Notifications
    ("standard", en::tr!("Standard (Chats + Updates)")),
    // i18n: Settings > Feature preset, an option: lightest footprint with Chats, Settings and Core only
    ("minimal", en::tr!("Minimal (Chats Only)")),
    // i18n: Settings > Feature preset, an option: all desktop feature modules enabled
    ("full", en::tr!("Full")),
];

macro_rules! color {
    ($name:literal, $role:literal, $label:expr, $description:expr, [$($alias:literal),*]) => {
        Spec {
            name: $name,
            key: COLOR_OVERRIDES_KEY,
            label: $label,
            description: $description,
            aliases: &[$($alias,)* "colour", "color", "theme colour", "palette"],
            section: COLOURS,
            kind: Kind::Color { role: $role },
            scope: Scope::Theme { field: $role },
        }
    };
}

/// Every setting, in the order the Settings view shows them.
pub static SPECS: &[Spec] = &[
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
    // ---- colours: every role the window draws, per reading theme
    color!(
        "color.text",
        "text",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of message text
        en::tr!("Message text"),
        // i18n: Settings > Colours, the line under the colour setting “Message text” saying what it colours
        en::tr!("Colour of message text"),
        ["text colour", "foreground", "font colour"]
    ),
    color!(
        "color.window",
        "window",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of the chat's and panes' background
        en::tr!("Background"),
        // i18n: Settings > Colours, the line under the colour setting “Background” saying what it colours
        en::tr!("Colour of the chat's and panes' background"),
        ["background", "bg", "backdrop"]
    ),
    color!(
        "color.raised",
        "raised",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of the explorer, dialogs and bars
        en::tr!("Raised surface"),
        // i18n: Settings > Colours, the line under the colour setting “Raised surface” saying what it colours
        en::tr!("Colour of the explorer, dialogs and bars"),
        ["panel", "sidebar background", "surface"]
    ),
    color!(
        "color.sunken",
        "sunken",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour behind code blocks and fields
        en::tr!("Sunken surface"),
        // i18n: Settings > Colours, the line under the colour setting “Sunken surface” saying what it colours
        en::tr!("Colour behind code blocks and fields"),
        ["code background", "inset", "well"]
    ),
    color!(
        "color.control",
        "control",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of buttons, fields and the selected chat
        en::tr!("Controls"),
        // i18n: Settings > Colours, the line under the colour setting “Controls” saying what it colours
        en::tr!("Colour of buttons, fields and the selected chat"),
        ["button", "field", "selected row"]
    ),
    color!(
        "color.hover",
        "hover",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of a row under the pointer
        en::tr!("Hover highlight"),
        // i18n: Settings > Colours, the line under the colour setting “Hover highlight” saying what it colours
        en::tr!("Colour of a row under the pointer"),
        ["hover background", "mouse over", "highlight"]
    ),
    color!(
        "color.border",
        "border",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of outlines around panes and controls
        en::tr!("Borders"),
        // i18n: Settings > Colours, the line under the colour setting “Borders” saying what it colours
        en::tr!("Colour of outlines around panes and controls"),
        ["outline", "frame", "stroke"]
    ),
    color!(
        "color.rule",
        "rule",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of separators and table lines
        en::tr!("Rules and separators"),
        // i18n: Settings > Colours, the line under the colour setting “Rules and separators” saying what it colours
        en::tr!("Colour of separators and table lines"),
        ["separator", "divider", "lines"]
    ),
    color!(
        "color.chrometext",
        "chromeText",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of names, titles and labels around the chat
        en::tr!("Interface text"),
        // i18n: Settings > Colours, the line under the colour setting “Interface text” saying what it colours
        en::tr!("Colour of names, titles and labels around the chat"),
        ["chrome text", "labels", "titles"]
    ),
    color!(
        "color.muted",
        "mutedText",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of secondary text: previews, details, quotes
        en::tr!("Secondary text"),
        // i18n: Settings > Colours, the line under the colour setting “Secondary text” saying what it colours
        en::tr!("Colour of secondary text: previews, details, quotes"),
        ["muted text", "grey text", "dim text"]
    ),
    color!(
        "color.faint",
        "faintText",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of the quietest text: stamps, hints
        en::tr!("Faint text"),
        // i18n: Settings > Colours, the line under the colour setting “Faint text” saying what it colours
        en::tr!("Colour of the quietest text: stamps, hints"),
        ["faint text", "hint text", "timestamp colour"]
    ),
    color!(
        "color.accent",
        "accent",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of highlights, the cursor, switches and section titles
        en::tr!("Accent"),
        // i18n: Settings > Colours, the line under the colour setting “Accent” saying what it colours
        en::tr!("Colour of highlights, the cursor, switches and section titles"),
        ["highlight", "primary", "brand"]
    ),
    color!(
        "color.accenttext",
        "accentText",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of text drawn on the accent
        en::tr!("Text on accent"),
        // i18n: Settings > Colours, the line under the colour setting “Text on accent” saying what it colours
        en::tr!("Colour of text drawn on the accent"),
        ["on accent", "badge text", "contrast text"]
    ),
    color!(
        "color.focus",
        "focus",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of the outline of the pane that has the keyboard
        en::tr!("Focused pane outline"),
        // i18n: Settings > Colours, the line under the colour setting “Focused pane outline” saying what it colours
        en::tr!("Colour of the outline of the pane that has the keyboard"),
        ["focus ring", "active pane", "keyboard outline"]
    ),
    color!(
        "color.bubble",
        "bubble",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour behind your own messages
        en::tr!("Your bubble"),
        // i18n: Settings > Colours, the line under the colour setting “Your bubble” saying what it colours
        en::tr!("Colour behind your own messages"),
        ["user bubble", "my messages", "balloon"]
    ),
    color!(
        "color.link",
        "link",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of links in messages
        en::tr!("Links"),
        // i18n: Settings > Colours, the line under the colour setting “Links” saying what it colours
        en::tr!("Colour of links in messages"),
        ["hyperlink", "url", "anchor"]
    ),
    color!(
        "color.success",
        "success",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of working agents and things that went well
        en::tr!("Success"),
        // i18n: Settings > Colours, the line under the colour setting “Success” saying what it colours
        en::tr!("Colour of working agents and things that went well"),
        ["green", "ok", "busy"]
    ),
    color!(
        "color.warning",
        "warning",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of warnings and stopped answers
        en::tr!("Warning"),
        // i18n: Settings > Colours, the line under the colour setting “Warning” saying what it colours
        en::tr!("Colour of warnings and stopped answers"),
        ["yellow", "caution", "orange"]
    ),
    color!(
        "color.danger",
        "danger",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour of errors and failed messages
        en::tr!("Danger"),
        // i18n: Settings > Colours, the line under the colour setting “Danger” saying what it colours
        en::tr!("Colour of errors and failed messages"),
        ["red", "error", "failure"]
    ),
    color!(
        "color.dangersurface",
        "dangerSurface",
        // i18n: Settings > Colours, a colour setting's name, the row label (noun). What it colours: Colour behind error banners
        en::tr!("Error background"),
        // i18n: Settings > Colours, the line under the colour setting “Error background” saying what it colours
        en::tr!("Colour behind error banners"),
        ["error background", "alert surface", "danger surface"]
    ),
    // ---- behaviour
    Spec {
        name: "follow",
        key: "conversation/followNewMessages",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Keep the chat scrolled to the newest message as answers arrive, while you are at the bottom
        label: en::tr!("Follow new messages"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Follow new messages” saying what it does.
        description: en::tr!("Keep the chat scrolled to the newest message as answers arrive, while you are at the bottom"),
        aliases: &["autoscroll", "auto scroll", "stick to bottom", "tail", "jump to new", "scroll lock"],
        section: BEHAVIOUR,
        kind: toggle(true),
        scope: G,
    },
    Spec {
        name: "scrollonsend",
        key: "conversation/scrollOnSend",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Jump to the bottom of the chat when you send a message while scrolled up
        label: en::tr!("Scroll to bottom on send"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Scroll to bottom on send” saying what it does.
        description: en::tr!("Jump to the bottom of the chat when you send a message while scrolled up"),
        aliases: &["scroll on send", "jump to bottom", "autoscroll on send", "stay scrolled up", "scroll down"],
        section: BEHAVIOUR,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "scrollspeed",
        key: "behaviour/scrollSpeed",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: How far the arrow keys, J/K and Page Up/Down move the chat, relative to normal
        label: en::tr!("Scroll speed"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Scroll speed” saying what it does.
        description: en::tr!("How far the arrow keys, J/K and Page Up/Down move the chat, relative to normal"),
        aliases: &["scroll step", "scrolling speed", "page speed", "line step", "behavior"],
        section: BEHAVIOUR,
        kind: number(100.0, 25.0, 400.0, 25.0, "%"),
        scope: G,
    },
    Spec {
        name: "interactionmode",
        key: INTERACTION_MODE_KEY,
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Standard desktop UI with direct typing and clean controls, or Keyboard focus with modal Esc/Insert navigation and inline shortcut hints
        label: en::tr!("Interaction mode"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Interaction mode” saying what it does.
        description: en::tr!("Standard desktop UI with direct typing and clean controls, or Keyboard focus with modal Esc/Insert navigation and inline shortcut hints"),
        aliases: &["ux mode", "keyboard focus", "standard mode", "conventional", "modal mode", "editing mode"],
        section: BEHAVIOUR,
        kind: Kind::Choice { default: "standard", options: INTERACTION_MODES, indexed: false },
        scope: G,
    },
    Spec {
        name: "modulespreset",
        key: MODULE_PRESET_KEY,
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Which feature modules are active on this desktop (Full, Standard with Chats and Updates, or Minimal with Chats only)
        label: en::tr!("Feature preset"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Feature preset” saying what it does.
        description: en::tr!("Which feature modules are active on this desktop (Full, Standard with Chats and Updates, or Minimal with Chats only)"),
        aliases: &["module preset", "modules", "features preset", "feature modules", "profile preset"],
        section: BEHAVIOUR,
        kind: Kind::Choice { default: "full", options: MODULE_PRESETS, indexed: false },
        scope: G,
    },
    Spec {
        name: "inpanelwebview",
        key: IN_PANEL_WEBVIEW_KEY,
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Render HTML reports and interactive forms inside the side panel on demand (Auto enables in Standard mode and disables in Keyboard focus mode)
        label: en::tr!("In-panel HTML preview"),
        // i18n: Settings page and Ctrl+K, the line under the preference “In-panel HTML preview” saying what it does.
        description: en::tr!("Render HTML reports and interactive forms inside the side panel on demand; Auto enables in Standard mode and disables in Keyboard focus mode"),
        aliases: &["webview", "htmlpreview", "html preview", "wry", "embedded preview", "panel webview"],
        section: BEHAVIOUR,
        kind: Kind::Choice { default: "auto", options: IN_PANEL_WEBVIEW_MODES, indexed: false },
        scope: G,
    },
    Spec {
        name: "attentionnumbers",
        key: ATTENTION_NUMBERS_KEY,
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Show Ctrl+J attention queue order numbers next to chats in the sidebar
        label: en::tr!("Attention queue numbers"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Attention queue numbers” saying what it does.
        description: en::tr!("Show Ctrl+J attention order numbers in the sidebar; Auto hides them in Standard mode and shows them in Keyboard focus mode"),
        aliases: &["queuenumbers", "ctrl+j", "ctrlj", "queue numbers", "queue order", "attention order", "sidebar numbers"],
        section: LAYOUT,
        kind: Kind::Choice { default: "auto", options: ATTENTION_NUMBERS_MODES, indexed: false },
        scope: G,
    },
    Spec {
        name: "vim",
        key: VIM_KEY,
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Use the window without Ctrl: Esc for Normal mode, then j/k, gg, /, : and Space for every action
        label: en::tr!("Vim mode"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Vim mode” saying what it does.
        description: en::tr!("Use the window without Ctrl: Esc for Normal mode, then j/k, gg, /, : and Space for every action"),
        aliases: &["vi", "vim keys", "modal keys", "normal mode", "no ctrl", "leader key", "hjkl"],
        section: BEHAVIOUR,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "doublepress",
        key: "keymap/doublePressMs",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: How quickly a key must be pressed twice to count as a double press
        label: en::tr!("Double-press window"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Double-press window” saying what it does.
        description: en::tr!("How quickly a key must be pressed twice to count as a double press"),
        aliases: &["double tap", "double click", "key repeat window", "chord timeout"],
        section: BEHAVIOUR,
        kind: number(300.0, 150.0, 1000.0, 50.0, "ms"),
        scope: G,
    },
    Spec {
        name: "previewonmove",
        key: "explorer/livePreview",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Show a chat as the explorer's cursor moves onto it, before Enter
        label: en::tr!("Preview on move"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Preview on move” saying what it does.
        description: en::tr!("Show a chat as the explorer's cursor moves onto it, before Enter"),
        aliases: &["live preview", "preview while browsing", "peek", "follow cursor"],
        section: BEHAVIOUR,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "notifyreplies",
        key: "notifications/replies",
        label: crate::notify_events::DESKTOP_LABEL,
        description: crate::notify_events::DESKTOP_ABOUT,
        aliases: &["notifications", "alerts", "notify", "popups", "toasts", "reply notifications"],
        section: NOTIFICATIONS,
        kind: toggle(true),
        scope: G,
    },
    Spec {
        name: "notifysound",
        key: "notifications/sound",
        label: crate::notify_events::SOUND_LABEL,
        description: crate::notify_events::SOUND_ABOUT,
        aliases: &["sounds", "chime", "ding", "audio alert", "beep", "notification sound"],
        section: NOTIFICATIONS,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "pausemobile",
        key: "notifications/pauseMobileWhileDesktopActive",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Hold back phone notifications while you are active at this desktop
        label: en::tr!("Pause phone alerts"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Pause phone alerts” saying what it does.
        description: en::tr!("Hold back phone notifications while you are active at this desktop"),
        aliases: &["mobile push", "phone notifications", "quiet phone", "push alerts"],
        section: NOTIFICATIONS,
        kind: toggle(true),
        scope: G,
    },
    Spec {
        name: "spokenreplies",
        key: "audio/muted",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Read agents' answers aloud
        label: en::tr!("Spoken replies"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Spoken replies” saying what it does.
        description: en::tr!("Read agents' answers aloud"),
        aliases: &["voice", "speech", "mute", "unmute", "tts", "read aloud", "sound"],
        section: BEHAVIOUR,
        kind: Kind::Toggle { default: true, inverted: true },
        scope: G,
    },
    Spec {
        name: "confirmstop",
        key: "behaviour/confirmStop",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Ask before stopping (Ctrl+.) or releasing an agent
        label: en::tr!("Confirm stop and release"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Confirm stop and release” saying what it does.
        description: en::tr!("Ask before stopping (Ctrl+.) or releasing an agent"),
        aliases: &["confirm dialogs", "are you sure", "confirmation", "safety", "prompt before stop"],
        section: BEHAVIOUR,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "linkopen",
        key: "behaviour/linkOpen",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: What a click on a link (or a link hint) does
        label: en::tr!("Opening links"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Opening links” saying what it does.
        description: en::tr!("What a click on a link (or a link hint) does"),
        aliases: &["links", "browser", "open urls", "copy links", "hyperlinks"],
        section: BEHAVIOUR,
        kind: Kind::Choice { default: "browser", options: LINKS, indexed: false },
        scope: G,
    },
    Spec {
        name: "startupnewagent",
        key: "launch/newAgentOnStartup",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Start a new agent when Clarp opens, instead of reopening the last chat
        label: en::tr!("New agent on startup"),
        // i18n: Settings page and Ctrl+K, the line under the preference “New agent on startup” saying what it does.
        description: en::tr!("Start a new agent when Pod opens, instead of reopening the last chat"),
        aliases: &["startup chat", "on launch", "open with new chat", "startup"],
        section: BEHAVIOUR,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "anonymousagents",
        key: "launch/anonymousAgents",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Start new agents without a persona by default
        label: en::tr!("Anonymous agents"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Anonymous agents” saying what it does.
        description: en::tr!("Start new agents without a persona by default"),
        aliases: &["no persona", "nameless", "plain agents", "agent identity"],
        section: BEHAVIOUR,
        kind: toggle(true),
        scope: G,
    },
    Spec {
        name: "reducedmotion",
        key: "appearance/reducedMotion",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Stop the shimmer, breathing rings and other animations
        label: en::tr!("Reduce motion"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Reduce motion” saying what it does.
        description: en::tr!("Stop the shimmer, breathing rings and other animations"),
        aliases: &["animations", "motion", "no animation", "accessibility", "still"],
        section: BEHAVIOUR,
        kind: toggle(false),
        scope: G,
    },
    Spec {
        name: "sendanimation",
        key: "appearance/sendAnimation",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: A sent message flies from the composer to its place in the chat
        label: en::tr!("Send animation"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Send animation” saying what it does.
        description: en::tr!("A sent message flies from the composer to its place in the chat"),
        aliases: &["send", "sending", "fly", "flight", "telegram", "bubble animation"],
        section: BEHAVIOUR,
        kind: toggle(true),
        scope: G,
    },
    Spec {
        name: "credentialsbackend",
        key: "credentials/backend",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Where device tokens are kept and read from: the OS keyring, a private 0600 file, or a custom shell command
        label: en::tr!("Credential store"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Credential store” saying what it does.
        description: en::tr!("Where device tokens are kept and read from: the OS keyring, a private 0600 file, or a custom shell command"),
        aliases: &["credential backend", "keyring", "unlock", "token store", "password manager", "secrets"],
        section: BEHAVIOUR,
        kind: Kind::Choice { default: "keyring", options: CREDENTIAL_BACKENDS, indexed: false },
        scope: G,
    },
    Spec {
        name: "credentialscommand",
        key: "credentials/command",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Shell command that prints the device token when Credential store is Custom command (uses {url}, {host}, CLARP_SERVER_URL, CLARP_SERVER_HOST)
        label: en::tr!("Credential lookup command"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Credential lookup command” saying what it does. {host}, {url} are written as they are (names the command receives)
        description: en::tr!("Shell command that prints the device token when Credential store is Custom command (uses {url}, {host}, CLARP_SERVER_URL, CLARP_SERVER_HOST)"),
        aliases: &["credential command", "unlock command", "token command", "lookup command", "secret command"],
        section: BEHAVIOUR,
        kind: Kind::Text { default: "" },
        scope: G,
    },
    Spec {
        name: "credentialsstorecommand",
        key: "credentials/storeCommand",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Optional shell command run when pairing to save a token; reads the token from standard input and receives {url}, {host}, CLARP_SERVER_URL, CLARP_SERVER_HOST
        label: en::tr!("Credential store command"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Credential store command” saying what it does. {host}, {url} are written as they are (names the command receives)
        description: en::tr!("Optional shell command run when pairing to save a token; reads the token from standard input and receives {url}, {host}, CLARP_SERVER_URL, CLARP_SERVER_HOST"),
        aliases: &["store command", "save token command", "credential save command"],
        section: BEHAVIOUR,
        kind: Kind::Text { default: "" },
        scope: G,
    },
    Spec {
        name: "credentialsremovecommand",
        key: "credentials/removeCommand",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Optional shell command run when forgetting a Host's token (uses {url}, {host}, CLARP_SERVER_URL, CLARP_SERVER_HOST)
        label: en::tr!("Credential remove command"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Credential remove command” saying what it does. {host}, {url} are written as they are (names the command receives)
        description: en::tr!("Optional shell command run when forgetting a Host's token (uses {url}, {host}, CLARP_SERVER_URL, CLARP_SERVER_HOST)"),
        aliases: &["remove command", "delete token command", "forget token command"],
        section: BEHAVIOUR,
        kind: Kind::Text { default: "" },
        scope: G,
    },
    Spec {
        name: "credentialsfile",
        key: "credentials/file",
        // i18n: Settings page and Ctrl+K, a preference's name, the row label. What it does: Optional path for the private 0600 token file when Credential store is Private file (defaults to credentials.json in the config folder)
        label: en::tr!("Credential file path"),
        // i18n: Settings page and Ctrl+K, the line under the preference “Credential file path” saying what it does.
        description: en::tr!("Optional path for the private 0600 token file when Credential store is Private file (defaults to credentials.json in the config folder)"),
        aliases: &["credential file", "token file", "credentials path"],
        section: BEHAVIOUR,
        kind: Kind::Text { default: "" },
        scope: G,
    },
];

pub fn specs() -> &'static [Spec] {
    SPECS
}
