#[allow(unused_imports)]
use super::{
    ATTENTION_NUMBERS_KEY, BEHAVIOUR, CHAT, COLOR_OVERRIDES_KEY, COLOURS, FONT_OVERRIDES_KEY,
    IN_PANEL_WEBVIEW_KEY, INTERACTION_MODE_KEY, Kind, LAYOUT, MODULE_PRESET_KEY, NOTIFICATIONS,
    Scope, Spec, THEME_KEY, TYPOGRAPHY, VIM_KEY, en,
};
#[allow(unused_imports)]
use super::specs::*;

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

/// Remaining settings, continuing `SPECS_A` in the order the Settings view shows them.
pub(super) const SPECS_B: &[Spec] = &[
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
        kind: Kind::Toggle { default: false, inverted: true },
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
