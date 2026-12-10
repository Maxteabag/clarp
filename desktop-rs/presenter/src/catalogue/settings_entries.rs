//! Static setting catalogue descriptors (`Entry` metadata) shared by the
//! Settings page and Ctrl+K command palette.

use clarp_core::notify_events;

use super::{Entry, e, en, keyed, shown};

pub const TIMESTAMPS: Entry = keyed(e(
    "timestamps",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Time beside each message.
    en::tr!("Timestamps"),
    "chats",
    // i18n: Settings page and Ctrl+K, the line under the setting “Timestamps” saying what it does
    en::tr!("Time beside each message."),
    shown!["time", "date", "clock", "message times", "stamps"],
), &["setting:timestampsVisible"]);

pub const SHOW_WHEN_READY: Entry = e(
    "show-when-ready",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Show replies once complete.
    en::tr!("Show when ready"),
    "chats",
    // i18n: Settings page and Ctrl+K, the line under the setting “Show when ready” saying what it does
    en::tr!("Show replies once complete."),
    &["stream", "streaming", "typing", "live text", "wait for answer", "toggle"],
);

pub const REDUCED_MOTION: Entry = e(
    "reduced-motion",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Disable animations and shimmer.
    en::tr!("Reduce motion"),
    "appearance",
    // i18n: Settings page and Ctrl+K, the line under the setting “Reduce motion” saying what it does
    en::tr!("Disable animations and shimmer."),
    &["animations", "animation", "motion", "accessibility", "reduce animations", "toggle", "still", "shimmer"],
);

pub const ACTIVITY: Entry = keyed(
    e(
        "activity",
        // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: How tool calls appear in chat.
        en::tr!("Tool activity"),
        "chats",
        // i18n: Settings page and Ctrl+K, the line under the setting “Tool activity” saying what it does
        en::tr!("How tool calls appear in chat."),
        &["tool calls", "tools", "collapse", "expand", "grouping", "group tools", "activity", "hide tools", "hide when done", "quiet chat", "work row"],
    ),
    &["tools"],
);

pub const SEND_WHILE_WORKING: Entry = e("send-while-working", clarp_core::send_while_working::TITLE, "chats", clarp_core::send_while_working::FOOTER, &["steer", "steer now", "after the turn", "stop and send", "while working", "busy", "interrupt"]);

pub const CLEAN_CHAT: Entry = e(
    "clean-chat",
    clarp_core::chat_view::TITLE,
    "chats",
    clarp_core::chat_view::SETTING_DETAIL,
    &["clean chat", "conversation view", "session view", "chat view", "session", "conversation", "only replies", "hide work", "running box", "fork"],
);

pub const AGENT_MESSAGES: Entry = e("agent-messages", clarp_core::coordination::SETTING, "chats", "Show inter-agent messages (Host setting).", &["coordination", "between agents", "agent to agent", "a2a", "hide agent messages", "quiet chat", "toggle"]);

pub const AGENT_MESSAGES_LINE: Entry = e("agent-messages-line", clarp_core::coordination::LINE_SETTING, "chats", "Show marker where agent messages are hidden.", &["agent messages line", "messages between agents", "hidden messages", "count line", "quiet chat", "toggle"]);

pub const LIVE_STATUS_LINE: Entry = e(
    "live-status-line",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Show current step and Stop above the composer.
    en::tr!("Live status line"),
    "chats",
    // i18n: Settings page and Ctrl+K, the line under the setting “Live status line” saying what it does
    en::tr!("Show current step and Stop above the composer."),
    &["status line", "stop hint", "activity bar under chat", "working indicator", "live status", "current tool", "progress line", "elapsed time"],
);

pub const PLAN_PREFLIGHT_CONTROLS: Entry = e(
    "plan-preflight-controls",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Show Edit steps, Approve & Run, and Request Changes under plan cards.
    en::tr!("Plan approval buttons"),
    "chats",
    // i18n: Settings page and Ctrl+K, the line under the setting “Plan approval buttons” saying what it does
    en::tr!("Show Edit steps, Approve & Run, and Request Changes under plan cards."),
    &["plan", "preflight", "approve and run", "edit steps", "request changes", "plan buttons", "confirm plan"],
);

pub const SHOW_QUEUE: Entry = keyed(
    e(
        "show-queue",
        // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Show waiting messages strip above composer.
        en::tr!("Show the queue"),
        "chats",
        // i18n: Settings page and Ctrl+K, the line under the setting “Show the queue” saying what it does
        en::tr!("Show waiting messages strip above composer."),
        &["queue", "queue strip", "waiting messages", "messages waiting", "send now", "hide queue", "show queue", "toggle"],
    ),
    &["toggle-queue"],
);

pub const SEND_ANIMATION: Entry = e(
    "send-animation",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Animate sent messages into the chat.
    en::tr!("Send animation"),
    "appearance",
    // i18n: Settings page and Ctrl+K, the line under the setting “Send animation” saying what it does
    en::tr!("Animate sent messages into the chat."),
    &["send", "sending", "message animation", "fly", "flight", "telegram", "bubble", "composer", "toggle"],
);

pub const ALL_HOSTS: Entry = e(
    "all-hosts",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: List chats from all paired Hosts.
    en::tr!("Show chats from all Hosts"),
    "chats",
    // i18n: Settings page and Ctrl+K, the line under the setting “Show chats from all Hosts” saying what it does
    en::tr!("List chats from all paired Hosts."),
    &["hosts", "all hosts", "paired hosts", "other hosts", "every host", "merge hosts", "servers", "multiple hosts", "combined list"],
);

pub const HOST_BADGES: Entry = e(
    "host-badges",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Show Host badge on rows and headers.
    en::tr!("Show the Host on each chat"),
    "chats",
    // i18n: Settings page and Ctrl+K, the line under the setting “Show the Host on each chat” saying what it does
    en::tr!("Show Host badge on rows and headers."),
    &["host badge", "host name", "which host", "badges", "host label", "server name", "where it lives"],
);

pub const TOOL_EXPLANATIONS: Entry = keyed(
    e(
        "tool-explanations",
        // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: The Host's plain-language explanation of each tool row.
        en::tr!("Tool explanations (Host)"),
        "chats",
        // i18n: Settings page and Ctrl+K, the line under the setting “Tool explanations (Host)” saying what it does
        en::tr!("The Host's plain-language explanation of each tool row."),
        &["explain", "explanations", "plain english", "narration", "tool labels", "toggle"],
    ),
    &["toggle-explanations"],
);

pub const SCROLL_DASHCAM: Entry = e(
    "scroll-dashcam",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Record recent scroll positions to report jump bugs.
    en::tr!("Scroll dashcam"),
    "diagnostics",
    // i18n: Settings page and Ctrl+K, the line under the setting “Scroll dashcam” saying what it does
    en::tr!("Record recent scroll positions to report jump bugs."),
    &["dashcam", "scroll", "flash", "jump", "diagnostics", "debug", "recorder", "jitter"],
);

pub const NARRATION: Entry = keyed(e(
    "narration",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Explain tool calls in plain English (uses AI).
    en::tr!("Plain-English tools"),
    "experiment",
    // i18n: Settings page and Ctrl+K, the line under the setting “Plain-English tools” saying what it does
    en::tr!("Explain tool calls in plain English (uses AI)."),
    &["narration", "narrator", "spark", "explain tools", "plain english", "toggle"],
), &["tool-narration"]);

pub const TOOL_DETAIL: Entry = e(
    "tool-detail",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: Explanation detail level.
    en::tr!("Tool detail"),
    "experiment",
    // i18n: Settings page and Ctrl+K, the line under the setting “Tool detail” saying what it does
    en::tr!("Explanation detail level."),
    &["detail level", "explanation", "verbosity", "narration", "audience", "explanations"],
);

pub const NEW_AGENT_ON_STARTUP: Entry = e(
    "new-agent-on-startup",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Opens the new-agent hub each time Clarp starts.
    en::tr!("Start a new agent when opening Pod"),
    "startup",
    // i18n: Settings page and Ctrl+K, the line under the setting “Start a new agent when opening Clarp” saying what it does
    en::tr!("Opens the new-agent hub each time Pod starts."),
    &["startup", "launch", "on open", "new session", "boot", "toggle"],
);

pub const ANONYMOUS_AGENTS: Entry = e(
    "anonymous-agents",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: New agents start without a contact's name and persona.
    en::tr!("Anonymous agents by default"),
    "agent",
    // i18n: Settings page and Ctrl+K, the line under the setting “Anonymous agents by default” saying what it does
    en::tr!("New agents start without a contact's name and persona."),
    &["anonymous", "nameless", "persona", "identity", "contact", "toggle"],
);

pub const NAV_RAIL: Entry = e(
    "nav-rail",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: The icon strip on the far left: Chats, Updates, Teams and Settings.
    en::tr!("Activity bar"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Activity bar” saying what it does
    en::tr!("The icon strip on the far left: Chats, Updates, Teams and Settings."),
    shown!["navigation rail", "nav rail", "rail", "left bar", "left side", "icons", "icon bar", "activity rail", "sidebar icons", "destinations"],
);

pub const EXPLORER: Entry = keyed(e(
    "explorer",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: The list of agents and chats beside the conversation.
    en::tr!("Explorer"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Explorer” saying what it does
    en::tr!("The list of agents and chats beside the conversation."),
    shown!["sidebar", "side bar", "side panel", "panel", "agents list", "chat list", "left panel"],
), &["sidebar"]);

pub const COMPACT_EXPLORER: Entry = keyed(e(
    "compact-explorer",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Shows only each chat's avatar and name in the explorer.
    en::tr!("Compact explorer"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Compact explorer” saying what it does
    en::tr!("Shows only each chat's avatar and name in the explorer."),
    &["dense", "condensed", "small rows", "avatar only", "sidebar", "toggle", "density"],
), &["toggle-compact"]);

pub const AVATAR_SIZE: Entry = e(
    "avatar-size",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: How large agents' portraits are in the explorer; opens a list of sizes.
    en::tr!("Agent picture size"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Agent picture size” saying what it does
    en::tr!("How large agents' portraits are in the explorer; opens a list of sizes."),
    &["avatar", "avatars", "portrait", "portraits", "profile picture", "photo", "face", "picture size", "bigger", "smaller"],
);

pub const LIVE_PREVIEW: Entry = keyed(e(
    "live-preview",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Opens the chat under the explorer's cursor while you move through the list.
    en::tr!("Explorer live preview"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Explorer live preview” saying what it does
    en::tr!("Opens the chat under the explorer's cursor while you move through the list."),
    &["preview", "peek", "follow cursor", "sidebar", "toggle", "browse"],
), &["toggle-preview"]);

pub const WORKSPACE_BAR: Entry = keyed(e(
    "workspace-bar",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: The strip of workspace tabs along the top.
    en::tr!("Workspace bar"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Workspace bar” saying what it does
    en::tr!("The strip of workspace tabs along the top."),
    shown!["workspaces", "tabs", "tab bar", "top bar", "strip"],
), &["setting:workspaceBarVisible"]);

pub const SHORTCUT_BAR: Entry = keyed(e(
    "shortcut-bar",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: The key hints along the bottom of the window.
    en::tr!("Shortcut bar"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Shortcut bar” saying what it does
    en::tr!("The key hints along the bottom of the window."),
    shown!["keybindings", "key bindings", "hints", "status bar", "bottom bar", "shortcuts", "footer"],
), &["shortcut-bar"]);

pub const MINIMAL_UI: Entry = e(
    "minimal-ui",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Hides chips, switches and other chrome for a quieter window.
    en::tr!("Minimal UI"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Minimal UI” saying what it does
    en::tr!("Hides chips, switches and other chrome for a quieter window."),
    shown!["zen", "focus mode", "distraction free", "clean", "simple", "chrome", "declutter"],
);

pub const READING_THEME: Entry = e(
    "reading-theme",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: The colours and typeface of the whole window; opens a list to pick one.
    en::tr!("Reading theme"),
    "appearance",
    // i18n: Settings page and Ctrl+K, the line under the setting “Reading theme” saying what it does
    en::tr!("The colours and typeface of the whole window; opens a list to pick one."),
    &["theme", "colours", "colors", "color scheme", "colour scheme", "dark mode", "light mode", "font", "typeface", "appearance", "skin", "contrast"],
);

pub const FONT: Entry = e(
    "font",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (an action row that opens or does something). What it does: The chat's typeface and size for this reading theme; opens the font picker.
    en::tr!("Font"),
    "appearance",
    // i18n: Settings page and Ctrl+K, the line under the setting “Font” saying what it does
    en::tr!("The chat's typeface and size for this reading theme; opens the font picker."),
    &["typeface", "font family", "monospace", "serif", "sans", "choose font"],
);

pub const FONT_SIZE: Entry = e(
    "font-size",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a number setting). What it does: How large the chat's text is for this reading theme; opens a list of sizes.
    en::tr!("Font size"),
    "appearance",
    // i18n: Settings page and Ctrl+K, the line under the setting “Font size” saying what it does
    en::tr!("How large the chat's text is for this reading theme; opens a list of sizes."),
    &["text size", "font size", "bigger text", "smaller text", "larger text", "type size", "letters", "reading size", "zoom text"],
);

pub const RESET_FONT: Entry = e(
    "reset-font",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (an action row that opens or does something). What it does: Goes back to the reading theme's own typeface and size.
    en::tr!("Reset font to theme default"),
    "appearance",
    // i18n: Settings page and Ctrl+K, the line under the setting “Reset font to theme default” saying what it does
    en::tr!("Goes back to the reading theme's own typeface and size."),
    &["font", "typeface", "revert", "default font", "undo font", "restore"],
);

pub const UI_SCALE: Entry = e(
    "ui-scale",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a number setting). What it does: How large the whole interface is drawn; opens a list of sizes.
    en::tr!("Interface size"),
    "appearance",
    // i18n: Settings page and Ctrl+K, the line under the setting “Interface size” saying what it does
    en::tr!("How large the whole interface is drawn; opens a list of sizes."),
    &["zoom", "scale", "size", "bigger", "smaller", "larger", "dpi", "everything bigger"],
);

pub const SPOKEN_REPLIES: Entry = keyed(e(
    "spoken-replies",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Reads agents' replies aloud.
    en::tr!("Spoken replies"),
    "audio",
    // i18n: Settings page and Ctrl+K, the line under the setting “Spoken replies” saying what it does
    en::tr!("Reads agents' replies aloud."),
    &["voice", "mute", "unmute", "speech", "tts", "audio", "sound", "read aloud", "voice replies", "toggle"],
), &["mute"]);

pub const VOICE_PROVIDER: Entry = e(
    "voice-provider",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: The Host's text-to-speech service; opens a list to pick one.
    en::tr!("Voice provider"),
    "audio",
    // i18n: Settings page and Ctrl+K, the line under the setting “Voice provider” saying what it does
    en::tr!("The Host's text-to-speech service; opens a list to pick one."),
    &["tts", "speech", "voice", "elevenlabs", "kokoro", "speaker"],
);

pub const VOICE_FALLBACK: Entry = e(
    "voice-fallback",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: The voice the Host uses when the main provider fails; opens a list.
    en::tr!("Voice fallback"),
    "audio",
    // i18n: Settings page and Ctrl+K, the line under the setting “Voice fallback” saying what it does
    en::tr!("The voice the Host uses when the main provider fails; opens a list."),
    &["backup voice", "tts fallback", "secondary", "speech", "voice"],
);

pub const DESKTOP_NOTIFICATIONS: Entry = e("desktop-notifications", notify_events::DESKTOP_LABEL, "notifications", notify_events::DESKTOP_ABOUT, &["notifications", "alerts", "notify", "popups", "toasts", "reply notifications", "toggle"]);

pub const NOTIFICATION_SOUND: Entry = e("notification-sound", notify_events::SOUND_LABEL, "notifications", notify_events::SOUND_ABOUT, &["sounds", "chime", "ding", "audio alert", "beep", "notification sound", "notifications", "toggle"]);

pub const PAUSE_MOBILE_PUSH: Entry = e(
    "pause-mobile-push",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Holds phone notifications while you are using this window.
    en::tr!("Pause phone alerts while active on desktop"),
    "notifications",
    // i18n: Settings page and Ctrl+K, the line under the setting “Pause phone alerts while active on desktop” saying what it does
    en::tr!("Holds phone notifications while you are using this window."),
    &["notifications", "notification", "push", "phone", "mobile", "alerts", "quiet", "do not disturb", "toggle"],
);

pub const CONNECTION: Entry = e(
    "connection",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (an action row that opens or does something). What it does: The Clarp Host this window talks to, and its address and state.
    en::tr!("Host connection"),
    "host",
    // i18n: Settings page and Ctrl+K, the line under the setting “Host connection” saying what it does
    en::tr!("The Pod Host this window talks to, and its address and state."),
    &["host", "server", "connect", "url", "address", "status"],
);

pub const ORCHESTRATOR: Entry = e(
    "orchestrator",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (an action row that opens or does something). What it does: The orchestrator that routes your messages to agents.
    en::tr!("Orchestrator settings"),
    "host",
    // i18n: Settings page and Ctrl+K, the line under the setting “Orchestrator settings” saying what it does
    en::tr!("The orchestrator that routes your messages to agents."),
    &["orchestrator", "routing", "router", "dispatch", "hands-free"],
);

pub const SHARED_FILESYSTEM: Entry = e(
    "shared-filesystem",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Lets the app open the Host's files directly (a trusted Host on this machine).
    en::tr!("Shared filesystem"),
    "host",
    // i18n: Settings page and Ctrl+K, the line under the setting “Shared filesystem” saying what it does
    en::tr!("Lets the app open the Host's files directly (a trusted Host on this machine)."),
    &["files", "local folders", "filesystem", "trusted host", "disk", "toggle"],
);

pub const INTERACTION_MODE: Entry = e(
    "interaction-mode",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice). What it does: Choose between Standard desktop controls and Keyboard focus mode with Esc/Insert navigation.
    en::tr!("Interaction mode"),
    "keyboard",
    // i18n: Settings page and Ctrl+K, the line under the setting “Interaction mode” saying what it does
    en::tr!("Choose between Standard desktop controls and Keyboard focus mode with modal Esc/Insert navigation."),
    &["mode", "ux mode", "standard", "keyboard focus", "conventional", "vim", "modal"],
);

pub const IN_PANEL_WEBVIEW: Entry = e(
    "in-panel-webview",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice). What it does: Render HTML reports and interactive forms inside the side panel on demand.
    en::tr!("In-panel HTML preview"),
    "behaviour",
    // i18n: Settings page and Ctrl+K, the line under the setting “In-panel HTML preview” saying what it does
    en::tr!("Render HTML reports and interactive forms inside the side panel on demand (lazy-loaded)."),
    &["webview", "htmlpreview", "html preview", "wry", "embedded preview", "panel webview"],
);

pub const ATTENTION_NUMBERS: Entry = e(
    "attention-numbers",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice). What it does: Show Ctrl+J attention queue order numbers in the sidebar.
    en::tr!("Attention queue numbers"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Attention queue numbers” saying what it does
    en::tr!("Show Ctrl+J attention order numbers next to chats in the sidebar."),
    &["queuenumbers", "ctrl+j", "ctrlj", "queue numbers", "queue order", "attention order", "sidebar numbers"],
);

pub const DOUBLE_PRESS: Entry = e(
    "double-press",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: How quickly the second press of a double press (Right Right) must follow; opens a list.
    en::tr!("Double-press window"),
    "keyboard",
    // i18n: Settings page and Ctrl+K, the line under the setting “Double-press window” saying what it does
    en::tr!("How quickly the second press of a double press (Right Right) must follow; opens a list."),
    &["double press", "double tap", "double click", "key timing", "delay", "speed", "milliseconds"],
);

pub const KEY_BINDINGS: Entry = e(
    "key-bindings",
    // i18n: Settings > Keyboard, action row label (noun): opens the key-binding editor
    en::tr!("Key bindings"),
    "keyboard",
    // i18n: Settings > Keyboard, the line under "Key bindings" saying what it does
    en::tr!("Opens the editor for every keyboard shortcut."),
    &["keymap", "shortcuts", "hotkeys", "keyboard", "rebind", "bindings"],
);

pub const COMMAND_PALETTE: Entry = e(
    "command-palette",
    // i18n: Settings > Keyboard, action row label (noun): opens the command palette (Ctrl+K)
    en::tr!("Command palette"),
    "keyboard",
    // i18n: Settings > Keyboard, the line under "Command palette" saying what it does
    en::tr!("Opens the quick command palette to search agents, settings and actions."),
    &["switcher", "palette", "commands", "quick open", "ctrl+k"],
);

/// All static setting entries defined in this module.
pub const ALL: &[Entry] = &[
    TIMESTAMPS,
    SHOW_WHEN_READY,
    REDUCED_MOTION,
    ACTIVITY,
    SEND_WHILE_WORKING,
    CLEAN_CHAT,
    AGENT_MESSAGES,
    AGENT_MESSAGES_LINE,
    LIVE_STATUS_LINE,
    PLAN_PREFLIGHT_CONTROLS,
    SHOW_QUEUE,
    SEND_ANIMATION,
    ALL_HOSTS,
    HOST_BADGES,
    TOOL_EXPLANATIONS,
    SCROLL_DASHCAM,
    NARRATION,
    TOOL_DETAIL,
    NEW_AGENT_ON_STARTUP,
    ANONYMOUS_AGENTS,
    NAV_RAIL,
    EXPLORER,
    COMPACT_EXPLORER,
    AVATAR_SIZE,
    LIVE_PREVIEW,
    WORKSPACE_BAR,
    SHORTCUT_BAR,
    MINIMAL_UI,
    READING_THEME,
    FONT,
    FONT_SIZE,
    RESET_FONT,
    UI_SCALE,
    SPOKEN_REPLIES,
    VOICE_PROVIDER,
    VOICE_FALLBACK,
    DESKTOP_NOTIFICATIONS,
    NOTIFICATION_SOUND,
    PAUSE_MOBILE_PUSH,
    CONNECTION,
    ORCHESTRATOR,
    SHARED_FILESYSTEM,
    INTERACTION_MODE,
    IN_PANEL_WEBVIEW,
    ATTENTION_NUMBERS,
    DOUBLE_PRESS,
    KEY_BINDINGS,
    COMMAND_PALETTE,
];
