//! Pure Settings page decluttering rules: which settings appear directly on
//! Day 1, which sit behind collapsed Advanced / Customize disclosures, and
//! which duplicate or ephemeral entries stay off the Settings page while
//! preserving `settings.json` persistence and `:set` compatibility.

use clarp_core::tr;

// i18n-screen: settings

pub const DISCLOSURE_THEME_COLORS: &str = "disclosure:theme-colors";
pub const DISCLOSURE_CHATS_ADVANCED: &str = "disclosure:chats-advanced";
pub const DISCLOSURE_APPEARANCE_LAYOUT: &str = "disclosure:appearance-layout";
pub const DISCLOSURE_READING_ADVANCED: &str = "disclosure:reading-advanced";
pub const DISCLOSURE_AUDIO_ADVANCED: &str = "disclosure:audio-advanced";
pub const DISCLOSURE_KEYBOARD_ADVANCED: &str = "disclosure:keyboard-advanced";
pub const DISCLOSURE_HOST_ADVANCED: &str = "disclosure:host-advanced";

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

    // DESK-071 / DESK-072 / DESK-074 / DESK-078 / DESK-079: Host & developer advanced settings.
    if section == "KEPT PROCESSES"
        || section == "ALL SETTINGS"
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
        return SettingPlacement::Collapsed(DISCLOSURE_HOST_ADVANCED);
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

    // DESK-058: Backup TTS provider.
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
        DISCLOSURE_HOST_ADVANCED => "HOST",
        _ => "HOST",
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
        "HOST" => &[DISCLOSURE_HOST_ADVANCED],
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
        DISCLOSURE_HOST_ADVANCED => (
            // i18n: Settings > Host & About, collapsible disclosure row for low-level Host, security, and settings-file tools
            tr!("Advanced host & developer…"),
            // i18n: Settings > Host & About, description under Advanced host & developer disclosure
            tr!("Shared filesystem override, kept processes, credential storage, scroll bug recorder, and settings import/export."),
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

/// Maps a Settings section to the top-level category tabs in Standard mode.
pub fn section_in_category(section: &str, category: &str) -> bool {
    match category {
        "" | "all" => true,
        "chats" => matches!(
            section,
            "CHATS" | "AGENT IDENTITY" | "BEHAVIOUR" | "EXPERIMENTS" | "STARTUP"
        ),
        "appearance" => matches!(section, "APPEARANCE" | "COLOURS"),
        "reading" => matches!(section, "TYPOGRAPHY" | "LAYOUT"),
        "audio" => matches!(section, "VOICE & AUDIO" | "NOTIFICATIONS"),
        "keyboard" => matches!(section, "KEYBOARD"),
        "host" => matches!(
            section,
            "HOST" | "KEPT PROCESSES" | "HOST STATUS" | "ALL SETTINGS" | "ABOUT" | "SETTINGS FILE" | "DIAGNOSTICS"
        ),
        _ => true,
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
