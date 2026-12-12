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
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Wait until a reply finishes before showing it.
    en::tr!("Show when ready"),
    "chats",
    // i18n: Settings page and Ctrl+K, the line under the setting “Show when ready” saying what it does
    en::tr!("Wait until a reply finishes before showing it."),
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

pub const AGENT_MESSAGES: Entry = e(
    "agent-messages",
    clarp_core::coordination::SETTING,
    "chats",
    // i18n: Settings page and Ctrl+K, the line under the setting “Show agent-to-agent messages” saying what it does
    en::tr!("Show behind-the-scenes messages between agents (shared across devices)."),
    &["coordination", "between agents", "agent to agent", "a2a", "hide agent messages", "quiet chat", "toggle"],
);

pub const AGENT_MESSAGES_LINE: Entry = e(
    "agent-messages-line",
    clarp_core::coordination::LINE_SETTING,
    "chats",
    // i18n: Settings page and Ctrl+K, the line under the setting “Show hidden agent-message divider” saying what it does
    en::tr!("Show a subtle divider where hidden agent messages were."),
    &["agent messages line", "messages between agents", "hidden messages", "count line", "quiet chat", "toggle"],
);

pub const LIVE_STATUS_LINE: Entry = e(
    "live-status-line",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Show current step and Stop above the message box.
    en::tr!("Live status line"),
    "chats",
    // i18n: Settings page and Ctrl+K, the line under the setting “Live status line” saying what it does
    en::tr!("Show current step and Stop above the message box."),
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
        // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Translate technical tool actions into simple English (shared across devices).
        en::tr!("Plain-English tool steps"),
        "chats",
        // i18n: Settings page and Ctrl+K, the line under the setting “Plain-English tool steps” saying what it does
        en::tr!("Translate technical tool actions into simple English (shared across devices)."),
        &["tool explanations", "explain", "explanations", "plain english", "narration", "tool labels", "toggle"],
    ),
    &["toggle-explanations"],
);

pub const SCROLL_DASHCAM: Entry = e(
    "scroll-dashcam",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Record recent scroll positions to help report scrolling glitches.
    en::tr!("Record scroll bugs"),
    "diagnostics",
    // i18n: Settings page and Ctrl+K, the line under the setting “Record scroll bugs” saying what it does
    en::tr!("Record recent scroll positions to help report scrolling glitches."),
    &["scroll dashcam", "dashcam", "scroll", "flash", "jump", "diagnostics", "debug", "recorder", "jitter"],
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
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Open the new-agent hub each time Pod starts.
    en::tr!("Open new-agent hub on launch"),
    "startup",
    // i18n: Settings page and Ctrl+K, the line under the setting “Open new-agent hub on launch” saying what it does
    en::tr!("Open the new-agent hub each time Pod starts instead of resuming the last chat."),
    &["start a new agent", "startup", "launch", "on open", "new session", "boot", "toggle"],
);

pub const ANONYMOUS_AGENTS: Entry = e(
    "anonymous-agents",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Start new agents as plain unnamed assistants instead of picking a character.
    en::tr!("Skip personas for new agents"),
    "agent",
    // i18n: Settings page and Ctrl+K, the line under the setting “Skip personas for new agents” saying what it does
    en::tr!("Start new agents as plain unnamed assistants instead of picking a character."),
    &["anonymous agents", "anonymous", "nameless", "persona", "identity", "contact", "toggle"],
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
    en::tr!("Sidebar"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Sidebar” saying what it does
    en::tr!("The list of agents and chats beside the conversation."),
    shown!["explorer", "side bar", "side panel", "panel", "agents list", "chat list", "left panel"],
), &["sidebar"]);

pub const COMPACT_EXPLORER: Entry = keyed(e(
    "compact-explorer",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Show only avatars and names in the sidebar.
    en::tr!("Compact sidebar"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Compact sidebar” saying what it does
    en::tr!("Show only avatars and names in the sidebar."),
    &["compact explorer", "dense", "condensed", "small rows", "avatar only", "sidebar", "toggle", "density"],
), &["toggle-compact"]);

pub const AVATAR_SIZE: Entry = e(
    "avatar-size",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: How large agent portraits are in the sidebar; opens a list of sizes.
    en::tr!("Agent picture size"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Agent picture size” saying what it does
    en::tr!("How large agent portraits are in the sidebar; opens a list of sizes."),
    &["avatar", "avatars", "portrait", "portraits", "profile picture", "photo", "face", "picture size", "bigger", "smaller"],
);

pub const LIVE_PREVIEW: Entry = keyed(e(
    "live-preview",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Open each chat automatically while arrow-navigating the sidebar.
    en::tr!("Open chat while arrow-navigating sidebar"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Open chat while arrow-navigating sidebar” saying what it does
    en::tr!("Open each chat automatically while arrow-navigating the sidebar."),
    &["explorer live preview", "preview", "peek", "follow cursor", "sidebar", "toggle", "browse"],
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
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Hide the search bar and filter tabs in the sidebar.
    en::tr!("Quiet sidebar"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Quiet sidebar” saying what it does
    en::tr!("Hide the search bar and filter tabs in the sidebar."),
    shown!["minimal ui", "zen", "focus mode", "distraction free", "clean", "simple", "chrome", "declutter"],
);

pub const READING_THEME: Entry = e(
    "reading-theme",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: The colour palette and typeface preset for the whole window.
    en::tr!("Theme"),
    "appearance",
    // i18n: Settings page and Ctrl+K, the line under the setting “Theme” saying what it does
    en::tr!("The colour palette and typeface preset for the whole window."),
    &["reading theme", "theme", "colours", "colors", "color scheme", "colour scheme", "dark mode", "light mode", "font", "typeface", "appearance", "skin", "contrast"],
);

pub const THEME_STUDIO: Entry = e(
    "theme-studio",
    // i18n: Settings and Ctrl+K, an action that opens the theme editor
    en::tr!("Theme Studio"),
    "appearance",
    // i18n: Settings and Ctrl+K, what the theme editor opens
    en::tr!("Edit and preview a theme in JSON or TOML."),
    &["theme editor", "edit theme", "custom theme", "json", "toml"],
);

pub const FONT: Entry = e(
    "font",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (an action row that opens or does something). What it does: Choose the chat font family and size for the current theme.
    en::tr!("Chat font"),
    "appearance",
    // i18n: Settings page and Ctrl+K, the line under the setting “Chat font” saying what it does
    en::tr!("Choose the chat font family and size for the current theme."),
    &["font", "typeface", "font family", "monospace", "serif", "sans", "choose font"],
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
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a number setting). What it does: Scale the whole window interface up or down.
    en::tr!("Interface scale"),
    "appearance",
    // i18n: Settings page and Ctrl+K, the line under the setting “Interface scale” saying what it does
    en::tr!("Scale the whole window interface up or down."),
    &["interface size", "zoom", "scale", "size", "bigger", "smaller", "larger", "dpi", "everything bigger"],
);

pub const SPOKEN_REPLIES: Entry = keyed(e(
    "spoken-replies",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Read agent replies aloud on this device.
    en::tr!("Spoken replies"),
    "audio",
    // i18n: Settings page and Ctrl+K, the line under the setting “Spoken replies” saying what it does
    en::tr!("Read agent replies aloud on this device."),
    &["voice", "mute", "unmute", "speech", "tts", "audio", "sound", "read aloud", "voice replies", "toggle"],
), &["mute"]);

pub const VOICE_PROVIDER: Entry = e(
    "voice-provider",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: Which voice service speaks replies aloud (shared across devices).
    en::tr!("Voice engine"),
    "audio",
    // i18n: Settings page and Ctrl+K, the line under the setting “Voice engine” saying what it does
    en::tr!("Which voice service speaks replies aloud (shared across devices)."),
    &["voice provider", "tts", "speech", "voice", "elevenlabs", "kokoro", "speaker"],
);

pub const VOICE_FALLBACK: Entry = e(
    "voice-fallback",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: Backup voice engine used when the primary provider fails (shared across devices).
    en::tr!("Backup voice engine"),
    "audio",
    // i18n: Settings page and Ctrl+K, the line under the setting “Backup voice engine” saying what it does
    en::tr!("Backup voice engine used when the primary provider fails (shared across devices)."),
    &["voice fallback", "backup voice", "tts fallback", "secondary", "speech", "voice"],
);

pub const TRANSCRIPTION_ENGINE: Entry = e(
    "transcription-engine",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice that opens a list). What it does: Which speech-to-text engine transcribes dictation on the Host (shared across devices).
    en::tr!("Transcription engine"),
    "audio",
    // i18n: Settings page and Ctrl+K, the line under the setting “Transcription engine” saying what it does
    en::tr!("Which speech-to-text engine transcribes dictation on the Host (shared across devices)."),
    &["transcription", "stt", "speech to text", "dictation", "gemini", "whisper", "transcribe", "microphone"],
);

pub const LIVE_TRANSCRIPTION: Entry = e(
    "live-transcription",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Stream dictation audio live to the Host for real-time captions while speaking.
    en::tr!("Live streaming transcription"),
    "audio",
    // i18n: Settings page and Ctrl+K, the line under the setting “Live streaming transcription” saying what it does
    en::tr!("Stream dictation audio live to the Host for real-time captions while speaking."),
    &["live transcription", "live streaming", "streaming stt", "realtime captions", "gemini live", "dictation", "speech", "toggle"],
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
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (an action row that opens or does something). What it does: Automatically route messages to the best-matching agent.
    en::tr!("Auto-routing"),
    "host",
    // i18n: Settings page and Ctrl+K, the line under the setting “Auto-routing” saying what it does
    en::tr!("Automatically route messages to the best-matching agent (shared across devices)."),
    &["orchestrator", "orchestrator settings", "routing", "router", "dispatch", "hands-free"],
);

pub const LOADED_SKILLS: Entry = e(
    "loaded-skills",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (noun phrase): opens the inspector showing loaded skills and MCP tools on the connected Host
    en::tr!("Loaded skills & tools"),
    "host",
    // i18n: Settings page and Ctrl+K, the line under the setting “Loaded skills & tools” saying what it does
    en::tr!("Inspect active Organization, Group, Personal skills and MCP tools on the connected Host."),
    &["loaded skills", "skills", "mcp", "tools", "loaded tools", "plugins"],
);

pub const SHARED_FILESYSTEM: Entry = e(
    "shared-filesystem",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a switch). What it does: Auto-enabled for local loopback Hosts; lets Pod open Host files directly on disk.
    en::tr!("Shared filesystem"),
    "host",
    // i18n: Settings page and Ctrl+K, the line under the setting “Shared filesystem” saying what it does
    en::tr!("Auto-enabled for local Hosts; manual override to open Host files directly on disk."),
    &["files", "local folders", "filesystem", "trusted host", "disk", "toggle"],
);

pub const INTERACTION_MODE: Entry = e(
    "interaction-mode",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice). What it does: Switch between Standard desktop controls and Keyboard Focus Mode with Vim navigation (Esc/Insert) and compact keyboard UI.
    en::tr!("Keyboard Focus Mode (Vim)"),
    "keyboard",
    // i18n: Settings page and Ctrl+K, the line under the setting “Keyboard Focus Mode (Vim)” saying what it does
    en::tr!("Switch between Standard desktop controls and Keyboard Focus Mode with Vim navigation (Esc / Insert) and compact keyboard UI."),
    &["interaction mode", "vim mode", "mode", "ux mode", "standard", "keyboard focus", "conventional", "vim", "modal", "hjkl"],
);

pub const IN_PANEL_WEBVIEW: Entry = e(
    "in-panel-webview",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice). What it does: Preview HTML reports and forms in the side panel instead of your browser.
    en::tr!("Open reports inside Pod"),
    "behaviour",
    // i18n: Settings page and Ctrl+K, the line under the setting “Open reports inside Pod” saying what it does
    en::tr!("Preview HTML reports and forms in the side panel instead of your browser."),
    &["in-panel html preview", "webview", "htmlpreview", "html preview", "wry", "embedded preview", "panel webview"],
);

pub const ATTENTION_NUMBERS: Entry = e(
    "attention-numbers",
    // i18n: Settings page and Ctrl+K, a setting's name, the row label (a choice). What it does: Show numbered Ctrl+J jump badges next to chats in the sidebar.
    en::tr!("Numbered jump badges (Ctrl+J)"),
    "layout",
    // i18n: Settings page and Ctrl+K, the line under the setting “Numbered jump badges (Ctrl+J)” saying what it does
    en::tr!("Show numbered Ctrl+J jump badges next to chats in the sidebar."),
    &["attention queue numbers", "queuenumbers", "ctrl+j", "ctrlj", "queue numbers", "queue order", "attention order", "sidebar numbers"],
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
    THEME_STUDIO,
    FONT,
    FONT_SIZE,
    RESET_FONT,
    UI_SCALE,
    SPOKEN_REPLIES,
    VOICE_PROVIDER,
    VOICE_FALLBACK,
    TRANSCRIPTION_ENGINE,
    LIVE_TRANSCRIPTION,
    DESKTOP_NOTIFICATIONS,
    NOTIFICATION_SOUND,
    PAUSE_MOBILE_PUSH,
    CONNECTION,
    ORCHESTRATOR,
    LOADED_SKILLS,
    SHARED_FILESYSTEM,
    INTERACTION_MODE,
    IN_PANEL_WEBVIEW,
    ATTENTION_NUMBERS,
    DOUBLE_PRESS,
    KEY_BINDINGS,
    COMMAND_PALETTE,
];
