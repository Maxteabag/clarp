//! Pure Settings page decluttering and Client vs Host scope rules: which
//! settings belong to This Computer (`settings.json`) vs the Connected Host
//! (server-wide), which appear directly on Day 1, which sit behind collapsed
//! Advanced / Customize disclosures, and which duplicate or ephemeral entries
//! stay off the Settings page while preserving `settings.json` persistence and
//! `:set` compatibility.

use clarp_core::tr;

// i18n-screen: settings

pub const SCOPE_CLIENT: &str = "client";
pub const SCOPE_HOST: &str = "host";

pub const DISCLOSURE_THEME_COLORS: &str = "disclosure:theme-colors";
pub const DISCLOSURE_CHATS_ADVANCED: &str = "disclosure:chats-advanced";
pub const DISCLOSURE_APPEARANCE_LAYOUT: &str = "disclosure:appearance-layout";
pub const DISCLOSURE_READING_ADVANCED: &str = "disclosure:reading-advanced";
pub const DISCLOSURE_AUDIO_ADVANCED: &str = "disclosure:audio-advanced";
pub const DISCLOSURE_KEYBOARD_ADVANCED: &str = "disclosure:keyboard-advanced";
pub const DISCLOSURE_CLIENT_ADVANCED: &str = "disclosure:client-advanced";
pub const DISCLOSURE_HOST_ADVANCED: &str = "disclosure:host-advanced";

/// Which side a setting changes: only this desktop app (`settings.json`) or
/// the connected Pod Host server-wide (shared across devices).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SettingScope {
    /// Stored locally on this computer (`settings.json`, keymap, credentials).
    Client,
    /// Stored on or served by the connected Pod Host across all devices.
    Host,
}

impl SettingScope {
    pub fn from_wire(scope: &str) -> Self {
        match scope {
            SCOPE_HOST => Self::Host,
            _ => Self::Client,
        }
    }

    pub fn wire(self) -> &'static str {
        match self {
            Self::Client => SCOPE_CLIENT,
            Self::Host => SCOPE_HOST,
        }
    }

    /// Short localized tag shown beside rows during cross-scope search.
    pub fn badge_label(self) -> String {
        match self {
            // i18n: Settings search result badge (noun): setting belongs to this desktop computer
            Self::Client => tr!("settings scope" => "Client"),
            // i18n: Settings search result badge (noun): setting belongs to the connected Pod Host
            Self::Host => tr!("settings scope" => "Host"),
        }
    }
}

/// Ordered canonical sections for each top-level Settings scope.
pub const CLIENT_SECTIONS: &[&str] = &[
    "CHATS",
    "BEHAVIOUR",
    "EXPERIMENTS",
    "APPEARANCE",
    "TYPOGRAPHY",
    "LAYOUT",
    "COLOURS",
    "VOICE & AUDIO",
    "NOTIFICATIONS",
    "KEYBOARD",
    "DIAGNOSTICS",
    "ALL SETTINGS",
    "ABOUT",
];

pub const HOST_SECTIONS: &[&str] = &[
    "HOST",
    "MANAGED ORGANIZATION",
    "SKILLS & TOOLS",
    "CHATS",
    "VOICE & AUDIO",
    "NOTIFICATIONS",
    "KEPT PROCESSES",
    "HOST STATUS",
];

/// Returns the ordered canonical sections for `scope`.
pub fn sections_for_scope(scope: SettingScope) -> &'static [&'static str] {
    match scope {
        SettingScope::Client => CLIENT_SECTIONS,
        SettingScope::Host => HOST_SECTIONS,
    }
}

/// Classifies a setting row (by catalogue ID and section) into `Client`
/// (saved locally on this computer) vs `Host` (calls a Host REST API or
/// reflects live connected-Host state).
pub fn scope_for(id: &str, section: &str) -> SettingScope {
    if matches!(section, "KEPT PROCESSES" | "HOST STATUS" | "SKILLS & TOOLS" | "MANAGED ORGANIZATION") {
        return SettingScope::Host;
    }
    // Host-wide per-event notification toggles (`POST /notification-settings`).
    if id.starts_with("notify-") {
        return SettingScope::Host;
    }
    // Explicit Host-backed settings & Host connection / routing dialogs:
    // - `send-while-working`: POST /send-settings
    // - `agent-messages`: POST /coordination-settings
    // - `tool-explanations`: POST /tool-explanations/settings
    // - `voice-provider`, `voice-fallback`: POST /tts/providers
    // - `transcription-engine`, `live-transcription`: POST /transcription-settings
    // - `connection`: connected Host pairing / switching dialog
    // - `orchestrator`: Host auto-routing settings API
    if matches!(
        id,
        "send-while-working"
            | "agent-messages"
            | "tool-explanations"
            | "voice-provider"
            | "voice-fallback"
            | "transcription-engine"
            | "live-transcription"
            | "connection"
            | "orchestrator"
            | "loaded-skills"
    ) {
        return SettingScope::Host;
    }
    // Client-local overrides that historically lived near HOST:
    if matches!(
        id,
        "shared-filesystem"
            | "credentialsbackend"
            | "credentialscommand"
            | "credentialsstorecommand"
            | "credentialsremovecommand"
            | "credentialsfile"
    ) {
        return SettingScope::Client;
    }
    if section == "HOST" {
        return SettingScope::Host;
    }
    SettingScope::Client
}

/// Where a registered setting appears on the Settings page when not searching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingPlacement {
    /// Shown directly in its section on Day 1.
    Primary,
    /// Hidden behind the named collapsed disclosure until toggled open (still
    /// surfaced immediately when searching Settings).
    Collapsed(&'static str),
    /// Omitted from the Settings page UI (duplicates, ephemeral toggles, or
    /// redundant modal actions).
    Omitted,
}

/// Classifies a setting row by its catalogue ID and section.
pub fn placement_for(id: &str, section: &str) -> SettingPlacement {
    // Removed from the Settings page UI:
    // - `vim` (DESK-068): 1:1 duplicate of `interaction-mode`
    // - `explorer` (DESK-025): ephemeral sidebar toggle (use Ctrl+B)
    // - `reset-font` (DESK-035): available inside the Font picker modal
    // - `command-palette` (DESK-077): action shortcut, not a setting
    // - `workspace-bar` (DESK-029): auto-shown when >1 workspace exists
    // - `send-animation` (DESK-012): governed by Reduce motion
    if matches!(
        id,
        "vim" | "explorer" | "reset-font" | "command-palette" | "workspace-bar" | "send-animation"
    ) {
        return SettingPlacement::Omitted;
    }

    // DESK-055: 20 raw hex theme color token overrides behind a collapsed disclosure.
    if id.starts_with("color.") || section == "COLOURS" {
        return SettingPlacement::Collapsed(DISCLOSURE_THEME_COLORS);
    }

    // Host-side kept processes & limits under Host Advanced disclosure.
    if section == "KEPT PROCESSES" {
        return SettingPlacement::Collapsed(DISCLOSURE_HOST_ADVANCED);
    }

    // DESK-071 / DESK-072 / DESK-074 / DESK-078 / DESK-079: Client-local file,
    // credentials, shared-filesystem override, and diagnostics settings.
    if section == "ALL SETTINGS"
        || section == "DIAGNOSTICS"
        || matches!(
            id,
            "shared-filesystem"
                | "credentialsbackend"
                | "credentialscommand"
                | "credentialsstorecommand"
                | "credentialsremovecommand"
                | "credentialsfile"
                | "scroll-dashcam"
                | "pref-edit-file"
                | "pref-export"
                | "pref-import"
                | "pref-reset-all"
        )
    {
        return SettingPlacement::Collapsed(DISCLOSURE_CLIENT_ADVANCED);
    }

    // DESK-024 / DESK-027 / DESK-030: Optional chrome bars & portrait size.
    if matches!(id, "nav-rail" | "shortcut-bar" | "avatar-size") {
        return SettingPlacement::Collapsed(DISCLOSURE_APPEARANCE_LAYOUT);
    }

    // DESK-038..DESK-054: Granular typography & layout pixel knobs.
    if matches!(
        id,
        "chromesize"
            | "codefont"
            | "codesize"
            | "paragraphspacing"
            | "headingscale"
            | "fontweight"
            | "explorerwidth"
            | "bubblewidth"
            | "messagespacing"
            | "panegap"
            | "borderwidth"
            | "focusborderwidth"
            | "radius"
            | "scrollbarwidth"
            | "scrollbar"
    ) {
        return SettingPlacement::Collapsed(DISCLOSURE_READING_ADVANCED);
    }

    // DESK-058: Backup TTS provider (Host-side).
    if id == "voice-fallback" {
        return SettingPlacement::Collapsed(DISCLOSURE_AUDIO_ADVANCED);
    }

    // DESK-028 / DESK-037 / DESK-066 / DESK-076: Power-user keyboard controls.
    if matches!(
        id,
        "double-press" | "attention-numbers" | "live-preview" | "scrollspeed"
    ) {
        return SettingPlacement::Collapsed(DISCLOSURE_KEYBOARD_ADVANCED);
    }

    // DESK-008..DESK-011 / DESK-016 / DESK-018..DESK-020 / DESK-063..DESK-065 / DESK-070:
    // Niche chat behaviour, micro-knobs, and experimental narration controls.
    if matches!(
        id,
        "live-status-line"
            | "plan-preflight-controls"
            | "show-queue"
            | "agent-messages-line"
            | "foldprompts"
            | "follow"
            | "scrollonsend"
            | "in-panel-webview"
            | "linkopen"
            | "chatzoom"
            | "narration"
            | "tool-detail"
    ) {
        return SettingPlacement::Collapsed(DISCLOSURE_CHATS_ADVANCED);
    }

    SettingPlacement::Primary
}

/// Canonical section that owns a disclosure row on the Settings page.
pub fn disclosure_section(disclosure_id: &str) -> &'static str {
    match disclosure_id {
        DISCLOSURE_THEME_COLORS => "APPEARANCE",
        DISCLOSURE_APPEARANCE_LAYOUT => "APPEARANCE",
        DISCLOSURE_CHATS_ADVANCED => "CHATS",
        DISCLOSURE_READING_ADVANCED => "LAYOUT",
        DISCLOSURE_AUDIO_ADVANCED => "VOICE & AUDIO",
        DISCLOSURE_KEYBOARD_ADVANCED => "KEYBOARD",
        DISCLOSURE_CLIENT_ADVANCED => "ALL SETTINGS",
        DISCLOSURE_HOST_ADVANCED => "KEPT PROCESSES",
        _ => "ALL SETTINGS",
    }
}

/// Disclosures attached to `section`, in display order.
pub fn disclosures_for_section(section: &str) -> &'static [&'static str] {
    match section {
        "CHATS" => &[DISCLOSURE_CHATS_ADVANCED],
        "APPEARANCE" => &[DISCLOSURE_THEME_COLORS, DISCLOSURE_APPEARANCE_LAYOUT],
        "LAYOUT" => &[DISCLOSURE_READING_ADVANCED],
        "VOICE & AUDIO" => &[DISCLOSURE_AUDIO_ADVANCED],
        "KEYBOARD" => &[DISCLOSURE_KEYBOARD_ADVANCED],
        "ALL SETTINGS" => &[DISCLOSURE_CLIENT_ADVANCED],
        "KEPT PROCESSES" => &[DISCLOSURE_HOST_ADVANCED],
        _ => &[],
    }
}

/// Localized `(label, description)` for a collapsible Settings disclosure row.
pub fn disclosure_copy(disclosure_id: &str) -> (String, String) {
    match disclosure_id {
        DISCLOSURE_THEME_COLORS => (
            // i18n: Settings > Appearance, collapsible disclosure row that reveals 20 individual theme colour overrides
            tr!("Customize theme colors…"),
            // i18n: Settings > Appearance, description under Customize theme colors disclosure
            tr!("Override individual text, surface, border, and accent colours for the current theme."),
        ),
        DISCLOSURE_APPEARANCE_LAYOUT => (
            // i18n: Settings > Appearance, collapsible disclosure row for optional window bars and avatar sizes
            tr!("Layout bars & sidebar options…"),
            // i18n: Settings > Appearance, description under Layout bars & sidebar options disclosure
            tr!("Show or hide optional toolbars and adjust sidebar portrait size."),
        ),
        DISCLOSURE_CHATS_ADVANCED => (
            // i18n: Settings > Chats, collapsible disclosure row for advanced chat behaviour and experiments
            tr!("Advanced chat settings…"),
            // i18n: Settings > Chats, description under Advanced chat settings disclosure
            tr!("Scroll behaviour, HTML report previews, link clicks, and experimental tool narration."),
        ),
        DISCLOSURE_READING_ADVANCED => (
            // i18n: Settings > Reading, collapsible disclosure row for fine-grained typography and spacing knobs
            tr!("Advanced typography & layout…"),
            // i18n: Settings > Reading, description under Advanced typography & layout disclosure
            tr!("Code font, spacing, pane borders, corner radius, and scrollbar sizing."),
        ),
        DISCLOSURE_AUDIO_ADVANCED => (
            // i18n: Settings > Audio & Alerts, collapsible disclosure row for backup voice provider
            tr!("Advanced audio…"),
            // i18n: Settings > Audio & Alerts, description under Advanced audio disclosure
            tr!("Backup text-to-speech engine when the primary provider is unavailable."),
        ),
        DISCLOSURE_KEYBOARD_ADVANCED => (
            // i18n: Settings > Keyboard, collapsible disclosure row for power-user keyboard timing and navigation
            tr!("Advanced keyboard…"),
            // i18n: Settings > Keyboard, description under Advanced keyboard disclosure
            tr!("Jump badges, sidebar arrow preview, scroll step speed, and double-press timing."),
        ),
        DISCLOSURE_CLIENT_ADVANCED => (
            // i18n: Settings > Client & File, collapsible disclosure row for local credentials, shared filesystem, diagnostics, and settings file tools
            tr!("Advanced client & file…"),
            // i18n: Settings > Client & File, description under Advanced client & file disclosure
            tr!("Credential storage, shared filesystem override, scroll bug recorder, and settings import/export."),
        ),
        DISCLOSURE_HOST_ADVANCED => (
            // i18n: Settings > Connected Host, collapsible disclosure row for Host-side warm tool processes and memory limits
            tr!("Kept processes & limits…"),
            // i18n: Settings > Connected Host, description under Kept processes & limits disclosure
            tr!("Warm tool processes kept running on the Host between messages, memory caps, and live load."),
        ),
        _ => (String::new(), String::new()),
    }
}

/// Whether a credential-store sub-field should be shown for the active backend
/// (`DESK-071`: hide the 4 shell/file sub-fields unless that backend is chosen).
pub fn is_credential_sub_visible(id: &str, backend: &str) -> bool {
    match id {
        "credentialsfile" => backend == "file",
        "credentialscommand" | "credentialsstorecommand" | "credentialsremovecommand" => {
            backend == "command"
        }
        _ => true,
    }
}

/// Maps a Settings section to the top-level category tabs within `scope`.
pub fn section_in_scope_category(scope: SettingScope, section: &str, category: &str) -> bool {
    match (scope, category) {
        (_, "" | "all") => true,
        (SettingScope::Client, "chats") => matches!(
            section,
            "CHATS" | "AGENT IDENTITY" | "BEHAVIOUR" | "EXPERIMENTS" | "STARTUP"
        ),
        (SettingScope::Client, "appearance") => matches!(section, "APPEARANCE" | "COLOURS"),
        (SettingScope::Client, "reading") => matches!(section, "TYPOGRAPHY" | "LAYOUT"),
        (SettingScope::Client, "audio") => matches!(section, "VOICE & AUDIO" | "NOTIFICATIONS"),
        (SettingScope::Client, "keyboard") => matches!(section, "KEYBOARD"),
        (SettingScope::Client, "client") => {
            matches!(section, "ALL SETTINGS" | "ABOUT" | "SETTINGS FILE" | "DIAGNOSTICS")
        }
        (SettingScope::Host, "processes") => matches!(section, "HOST" | "MANAGED ORGANIZATION" | "SKILLS & TOOLS" | "KEPT PROCESSES"),
        (SettingScope::Host, "chats") => matches!(section, "CHATS" | "NOTIFICATIONS"),
        (SettingScope::Host, "speech") => matches!(section, "VOICE & AUDIO"),
        (SettingScope::Host, "status") => matches!(section, "MANAGED ORGANIZATION" | "SKILLS & TOOLS" | "HOST STATUS"),
        _ => true,
    }
}

/// Legacy single-scope category matcher (retained for compatibility with
/// callers filtering Client sections without an explicit scope).
pub fn section_in_category(section: &str, category: &str) -> bool {
    match category {
        "host" => matches!(
            section,
            "HOST" | "KEPT PROCESSES" | "HOST STATUS"
        ),
        other => section_in_scope_category(SettingScope::Client, section, other),
    }
}

/// Formats the right-hand summary badge of a disclosure row (e.g. `20 colors`, `4 settings`).
pub fn disclosure_detail(disclosure_id: &str, item_count: usize, expanded: bool) -> String {
    if expanded {
        // i18n: Settings disclosure row, status badge when expanded (adjective/verb)
        return tr!("Hide");
    }
    if disclosure_id == DISCLOSURE_THEME_COLORS {
        // i18n: Settings disclosure row, collapsed count badge for theme colour overrides; {n} is the count
        tr!("{n} color" | "{n} colors" % item_count as i64)
    } else {
        // i18n: Settings disclosure row, collapsed count badge for advanced settings; {n} is the count
        tr!("{n} setting" | "{n} settings" % item_count as i64)
    }
}
