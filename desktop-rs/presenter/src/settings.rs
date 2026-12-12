//! Pure headless presenter for Settings search matching, numeric stepping,
//! option lists, and detail label formatting.

use clarp_core::json::Object;
use clarp_core::reading_theme::{FontOverride, ResolvedFont};
use clarp_core::tr;
use clarp_core::transcription::{
    ENGINE_GEMINI_SMART, ENGINE_GEMINI_VERBATIM, TranscriptionCapabilities, engine_display_name,
};
use serde_json::Value;

// i18n-screen: settings

/// This device shows the quiet line where agent messages were.
pub const COORDINATION_LINE: &str = "conversation/coordinationLine";
/// The double-press windows offered, in milliseconds.
pub const DOUBLE_PRESS_MS: [u64; 8] = [150, 200, 250, 300, 400, 500, 700, 1000];
/// The chat's font sizes offered, in pixels.
pub const FONT_SIZE_MIN: f64 = 11.0;
pub const FONT_SIZE_MAX: f64 = 28.0;

/// One option of a choice: the value stored, the label shown, a line about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub value: String,
    pub label: String,
    pub description: String,
}

impl Choice {
    pub fn new(value: impl Into<String>, label: impl Into<String>) -> Self {
        Choice {
            value: value.into(),
            label: label.into(),
            description: String::new(),
        }
    }

    pub fn about(self, description: impl Into<String>) -> Self {
        Choice {
            description: description.into(),
            ..self
        }
    }
}

/// Text marked with English keys translated in the app's current language.
pub fn local(english: &str) -> String {
    if english.is_empty() {
        return String::new();
    }
    clarp_core::i18n::translate("", english, "", None, &[])
}

// ---- Numeric stepping & formatting ------------------------------------------

/// `now` moved `delta` steps, kept within `min..=max`.
pub fn stepped(now: f64, delta: i32, min: f64, max: f64, step: f64) -> f64 {
    tidy(now + f64::from(delta) * step, places(now, step)).clamp(min, max)
}

/// Rounds away float noise at `places` decimals (0.1 + 0.2 is 0.3).
fn tidy(value: f64, places: usize) -> f64 {
    let scale = 10f64.powi(places as i32);
    (value * scale).round() / scale
}

/// The decimals a value needs: its step's, or its own when it falls between steps.
fn places(value: f64, step: f64) -> usize {
    decimals(step).max(decimals(tidy(value, 6)))
}

/// How many decimals a step needs: 1 -> 0, 0.05 -> 2.
fn decimals(step: f64) -> usize {
    (0..6)
        .find(|places| {
            let scale = 10f64.powi(*places);
            ((step * scale).round() - step * scale).abs() < 1e-9
        })
        .unwrap_or(6) as usize
}

/// A number as stored and listed: as many decimals as its step needs.
pub fn number_text(value: f64, step: f64) -> String {
    let places = places(value, step);
    format!("{:.*}", places, tidy(value, places))
}

/// A number's text with its unit, as the settings page shows it.
pub fn with_unit(number: &str, unit: &str) -> String {
    match unit {
        "" => number.to_owned(),
        "%" => format!("{number}%"),
        unit => format!("{number} {unit}"),
    }
}

/// A number as the settings page shows it, in the app's language: its
/// decimal separator, and the unit written as the language writes it.
pub fn shown_number(value: f64, step: f64, unit: &str) -> String {
    let p = places(value, step);
    let number =
        clarp_core::i18n::format::decimal(clarp_core::i18n::current(), tidy(value, p), p as u8);
    match unit {
        "" => number,
        // i18n: Settings, a size or distance value; {} is the number, "px" is pixels
        "px" => tr!("{} px", number),
        // i18n: Settings, a percentage value; {} is the number
        "%" => tr!("{}%", number),
        // i18n: Settings, a time value; {} is the number, "ms" is milliseconds
        "ms" => tr!("{} ms", number),
        // i18n: Settings, a time value; {} is the number, "min" is minutes (abbreviated)
        "min" => tr!("{} min", number),
        // i18n: Settings, a memory size; {} is the number, "MB" is megabytes
        "MB" => tr!("{} MB", number),
        unit => with_unit(&number, unit),
    }
}

/// The settings page's sections, in order.
pub const SECTIONS: &[&str] = &[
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
    "HOST",
    "SKILLS & TOOLS",
    "KEPT PROCESSES",
    "HOST STATUS",
    "DIAGNOSTICS",
    "ALL SETTINGS",
    "ABOUT",
];

/// A section's title as the settings page shows it, in the app's language.
pub fn section_title(section: &str) -> String {
    match section {
        // i18n: Settings page, section heading in capitals: chat settings (noun)
        "CHATS" => tr!("CHATS"),
        // i18n: Settings page, section heading in capitals: features still being tried (noun)
        "EXPERIMENTS" => tr!("EXPERIMENTS"),
        // i18n: Settings page, section heading in capitals: what happens when the app opens (noun)
        "STARTUP" => tr!("STARTUP"),
        // i18n: Settings page, section heading in capitals: whether new agents get a contact's name and persona
        "AGENT IDENTITY" => tr!("AGENT IDENTITY"),
        // i18n: Settings page, section heading in capitals: how the app looks (noun)
        "APPEARANCE" => tr!("APPEARANCE"),
        // i18n: Settings page, section heading in capitals: fonts and text sizes (noun)
        "TYPOGRAPHY" => tr!("TYPOGRAPHY"),
        // i18n: Settings page, section heading in capitals: spacing and placement of the window's parts (noun)
        "LAYOUT" => tr!("LAYOUT"),
        // i18n: Settings page, section heading in capitals: colour settings (noun)
        "COLOURS" => tr!("COLOURS"),
        // i18n: Settings page, section heading in capitals: spoken replies and voice settings
        "VOICE & AUDIO" => tr!("VOICE & AUDIO"),
        // i18n: Settings page, section heading in capitals: notification settings (noun)
        "NOTIFICATIONS" => tr!("NOTIFICATIONS"),
        // i18n: Settings page, section heading in capitals: how the app behaves (noun)
        "BEHAVIOUR" => tr!("BEHAVIOUR"),
        // i18n: Settings page, section heading in capitals: the Clarp Host this window talks to; Host is the product noun
        "HOST" => tr!("HOST"),
        // i18n: Settings page, section heading in capitals: active skills and MCP tools loaded on the connected Host
        "SKILLS & TOOLS" => tr!("SKILLS & TOOLS"),
        // i18n: Settings page, section heading in capitals: organization-managed Host status and routing profiles
        "MANAGED ORGANIZATION" => tr!("MANAGED ORGANIZATION"),
        // i18n: Settings page, section heading in capitals: the Host's tool processes kept running between messages
        "KEPT PROCESSES" => tr!("KEPT PROCESSES"),
        // i18n: Settings page, section heading in capitals: how the Host is doing (its diagnostics); Host is the product noun
        "HOST STATUS" => tr!("HOST STATUS"),
        // i18n: Settings page, section heading in capitals: keyboard settings and key bindings (noun)
        "KEYBOARD" => tr!("KEYBOARD"),
        // i18n: Settings page, section heading in capitals: the settings file and actions on every setting
        "ALL SETTINGS" => tr!("ALL SETTINGS"),
        // i18n: Settings page, section heading in capitals: the app's and the Host's versions
        "ABOUT" => tr!("ABOUT"),
        // i18n: Settings page, section heading in capitals: diagnostic recorders for reporting bugs (noun)
        "DIAGNOSTICS" => tr!("DIAGNOSTICS"),
        // i18n: Settings page, section heading in capitals: problems found in the settings file and the result of an export or import
        "SETTINGS FILE" => tr!("SETTINGS FILE"),
        other => local(other),
    }
}

/// The steps from `min` to `max`, with `now` among them when it falls between.
pub fn steps(min: f64, max: f64, step: f64, now: f64) -> Vec<f64> {
    let count = ((max - min) / step).round().max(0.0) as usize;
    let mut out: Vec<f64> = (0..=count)
        .map(|i| tidy(min + i as f64 * step, decimals(step)))
        .collect();
    let now = tidy(now, places(now, step));
    if now >= min && now <= max && !out.iter().any(|v| (v - now).abs() < 1e-9) {
        out.push(now);
        out.sort_by(f64::total_cmp);
    }
    out
}

// ---- Fuzzy search scoring ---------------------------------------------------

pub use crate::settings_search::{
    CompiledQuery, as_typed, contains_ignore_case, near, score, score_compiled,
    score_compiled_with_group, score_compiled_with_opts,
};

// ---- Settings option lists & formatters -------------------------------------

/// Tool activity's options, in the app's language: (label, description).
pub fn activity_options() -> [(String, String); 4] {
    [
        (
            // i18n: Settings > Tool activity, option (adjective): every turn's tool calls folded into one row
            tr!("Grouped"),
            // i18n: Settings > Tool activity, the line under the option "Grouped"
            tr!("One collapsible work row per turn."),
        ),
        (
            // i18n: Settings > Tool activity, option: every tool call is always shown
            tr!("Always visible"),
            // i18n: Settings > Tool activity, the line under the option "Always visible"
            tr!("Every tool call as its own row."),
        ),
        (
            // i18n: Settings > Tool activity, option (imperative-like name): older tool calls are grouped, recent ones shown
            tr!("Group old"),
            // i18n: Settings > Tool activity, the line under the option "Group old"
            tr!("Recent calls shown; older ones grouped."),
        ),
        (
            // i18n: Settings > Tool activity, option: tool calls are hidden once the turn is finished
            tr!("Hide when done"),
            // i18n: Settings > Tool activity, the line under the option "Hide when done"
            tr!("Visible only while the turn runs."),
        ),
    ]
}

/// A tool-detail level's name in the app's language.
pub fn detail_level_name(level: usize, english: &str) -> String {
    match level {
        // i18n: Settings > Tool detail, level 1 of 5 (noun): explanations written for developers, the original tool calls
        0 => tr!("Developer"),
        // i18n: Settings > Tool detail, level 2 of 5 (adjective): actions with commands and paths
        1 => tr!("Technical"),
        // i18n: Settings > Tool detail, level 3 of 5 (adjective): actions with key technical details
        2 => tr!("Balanced"),
        // i18n: Settings > Tool detail, level 4 of 5: everyday language, no code or paths
        3 => tr!("Plain English"),
        // i18n: Settings > Tool detail, level 5 of 5 (adjective): explained in the simplest everyday terms, no technical jargon
        4 => tr!("Simple"),
        _ => local(english),
    }
}

/// Narrator detail-level choices with localized "No AI" / "Uses AI" descriptions.
pub fn narrator_detail_choices() -> Vec<Choice> {
    clarp_engine::Engine::narrator_detail_levels()
        .iter()
        .enumerate()
        .map(|(i, name)| {
            let about = if i == 0 {
                // i18n: Settings > Tool detail, the line beside the first level: it explains tools without an AI model
                tr!("No AI")
            } else {
                // i18n: Settings > Tool detail, the line beside the other levels: an AI model writes the explanations
                tr!("Uses AI")
            };
            Choice::new(i.to_string(), detail_level_name(i, name)).about(about)
        })
        .collect()
}

/// An agent picture size's name in the app's language.
pub fn avatar_size_name(id: &str, english: &str) -> String {
    match id {
        // i18n: Settings > Agent picture size, option (adjective): the small portrait size
        "small" => tr!("size" => "Small"),
        // i18n: Settings > Agent picture size, option (adjective): the medium portrait size
        "medium" => tr!("size" => "Medium"),
        // i18n: Settings > Agent picture size, option (adjective): the large portrait size
        "large" => tr!("size" => "Large"),
        _ => local(english),
    }
}

/// Formats the Font setting's detail value.
pub fn format_font_detail(chosen: Option<&FontOverride>, font: &ResolvedFont) -> String {
    match (chosen, &font.missing) {
        // i18n: Settings > Font, the row's value when the chosen font is missing; {0} the missing font, {1} the font used instead, {2} the size in pixels
        (_, Some(missing)) => tr!(
            "{0} is not installed · using {1} · {2} px",
            missing,
            font.family,
            font.size
        ),
        // i18n: Settings > Font, the row's value for a font the user chose; {0} the font, {1} its size in pixels
        (Some(_), None) => tr!("{0} · {1} px · your choice", font.family, font.size),
        // i18n: Settings > Font, the row's value for the reading theme's own font; {0} the font, {1} its size in pixels
        (None, None) => tr!("{0} · {1} px · theme default", font.family, font.size),
    }
}

/// Formats the Font size setting's detail value.
pub fn format_font_size_detail(chosen: Option<&FontOverride>, theme_size: f64) -> String {
    match chosen.and_then(|c| c.size) {
        Some(size) => shown_number(size, 1.0, "px"),
        // i18n: Settings > Font size, the row's value when it is the reading theme's own size; {} is the size in pixels
        None => tr!("{} px · theme default", theme_size),
    }
}

/// Formats the Reset font action's detail value.
pub fn format_reset_font_detail(
    has_override: bool,
    theme_font: &str,
    theme_size: f64,
) -> String {
    if has_override {
        // i18n: Settings > Reset font to theme default, the row's value: what the reset goes back to; {0} the theme's font, {1} its size in pixels
        tr!("Back to {0} · {1} px", theme_font, theme_size)
    } else {
        // i18n: Settings > Reset font to theme default, the row's value when nothing is changed
        tr!("Already the theme default")
    }
}

/// The voice providers the Host offers, as `Choice`s; `with_none` adds "No fallback" first.
pub fn tts_provider_choices(tts: &Object, with_none: bool) -> Vec<Choice> {
    // i18n: Settings > Voice fallback, the first option: no second voice when the main one fails
    let mut out = if with_none {
        // i18n: Settings, voice option that disables switching to a second voice on failure
        vec![Choice::new("none", tr!("No fallback"))]
    } else {
        Vec::new()
    };
    for provider in tts.get("providers").and_then(Value::as_array).into_iter().flatten() {
        let text = |key: &str| {
            provider
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        let id = text("id");
        if id.is_empty() {
            continue;
        }
        let label = [text("name"), text("label")]
            .into_iter()
            .find(|l| !l.is_empty())
            .unwrap_or_else(|| id.clone());
        out.push(Choice::new(id, label));
    }
    out
}

/// Formats the active TTS provider's display label.
pub fn format_tts_provider_detail(tts: &Object) -> String {
    let now = tts
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let label = tts_provider_choices(tts, false)
        .into_iter()
        .find(|c| c.value == now)
        .map(|c| c.label);
    // i18n: Settings > Voice provider, the row's value when the Host has not said which provider it uses
    label.unwrap_or_else(|| if now.is_empty() { tr!("Unknown") } else { now })
}

/// Description shown under a transcription engine option in Settings.
fn transcription_engine_about(id: &str, weight: &str) -> String {
    match id {
        // i18n: Settings > Transcription engine, description under "Gemini Transcribe 1"
        ENGINE_GEMINI_VERBATIM => tr!("Cloud · verbatim transcription"),
        // i18n: Settings > Transcription engine, description under "Gemini Transcribe 1 (Smart)"
        ENGINE_GEMINI_SMART => tr!("Cloud · cleans filler words and stutters"),
        _ if weight == "cloud" => {
            // i18n: Settings > Transcription engine, description under a cloud speech-to-text engine
            tr!("Cloud speech-to-text")
        }
        _ if !weight.is_empty() => {
            // i18n: Settings > Transcription engine, description under a local speech-to-text engine running on the Host
            tr!("Local on Host")
        }
        _ => String::new(),
    }
}

/// Available Host transcription engines as Settings picker choices.
pub fn transcription_engine_choices(
    caps: &TranscriptionCapabilities,
    gemini_feature: bool,
) -> Vec<Choice> {
    let mut out = Vec::new();
    for model in caps.models.iter().filter(|m| m.available) {
        let label = engine_display_name(&model.id, &model.name);
        let about = transcription_engine_about(&model.id, &model.weight);
        out.push(Choice::new(model.id.clone(), label).about(about));
    }
    if out.is_empty() && gemini_feature && caps.available {
        for id in [ENGINE_GEMINI_VERBATIM, ENGINE_GEMINI_SMART] {
            out.push(
                Choice::new(id, engine_display_name(id, ""))
                    .about(transcription_engine_about(id, "cloud")),
            );
        }
    }
    if !caps.engine.is_empty() && !out.iter().any(|c| c.value == caps.engine) {
        let label = engine_display_name(&caps.engine, "");
        let about = transcription_engine_about(&caps.engine, "");
        out.push(Choice::new(caps.engine.clone(), label).about(about));
    }
    out
}

/// Formats the active Host transcription engine's display label.
pub fn format_transcription_engine_detail(caps: &TranscriptionCapabilities) -> String {
    let active = if !caps.engine.is_empty() {
        caps.engine.as_str()
    } else {
        caps.default_model.as_str()
    };
    if active.is_empty() {
        // i18n: Settings > Transcription engine, the row's value when the Host has not said which engine it uses
        return tr!("Unknown");
    }
    if let Some(model) = caps.models.iter().find(|m| m.id == active) {
        return engine_display_name(&model.id, &model.name);
    }
    engine_display_name(active, "")
}

/// The catalogue id of a notification event's switch (`notify-reply`).
pub fn event_setting_id(id: &str) -> &'static str {
    match id {
        "reply" => "notify-reply",
        "needs_you" => "notify-needs-you",
        "failed" => "notify-failed",
        "update" => "notify-update",
        "job_done" => "notify-job-done",
        "helper_report" => "notify-helper-report",
        "call" => "notify-call",
        "account" => "notify-account",
        _ => "notify-event",
    }
}

pub fn interaction_mode_choices() -> Vec<Choice> {
    vec![
        Choice::new(
            "standard",
            // i18n: Settings > Keyboard Focus Mode (Vim), option name
            tr!("Standard"),
        )
        // i18n: Settings > Keyboard Focus Mode (Vim), description of Standard mode
        .about(tr!("Conventional desktop UI with direct typing, clean hover controls, and proportional typography.")),
        Choice::new(
            "keyboard",
            // i18n: Settings > Keyboard Focus Mode (Vim), option name
            tr!("Keyboard focus (Vim)"),
        )
        // i18n: Settings > Keyboard Focus Mode (Vim), description of Keyboard focus mode
        .about(tr!("Enables Vim modal navigation (Esc / Insert), leader keys, compact keyboard UI, and inline shortcut hints.")),
    ]
}

pub fn in_panel_webview_choices() -> Vec<Choice> {
    vec![
        Choice::new(
            "auto",
            // i18n: Settings > Open reports inside Pod, option name
            tr!("Auto (Standard mode)"),
        )
        // i18n: Settings > Open reports inside Pod, description of Auto
        .about(tr!("Preview in the side panel in Standard mode; open in browser in Keyboard Focus Mode.")),
        Choice::new(
            "on",
            // i18n: Settings > Open reports inside Pod, option name
            tr!("On"),
        )
        // i18n: Settings > Open reports inside Pod, description of On
        .about(tr!("Always preview HTML reports and forms inside the side panel.")),
        Choice::new(
            "off",
            // i18n: Settings > Open reports inside Pod, option name
            tr!("Off"),
        )
        // i18n: Settings > Open reports inside Pod, description of Off
        .about(tr!("Always open HTML reports and forms in your system browser.")),
    ]
}

pub fn attention_numbers_choices() -> Vec<Choice> {
    vec![
        Choice::new(
            "auto",
            // i18n: Settings > Numbered jump badges (Ctrl+J), option name
            tr!("Auto (Keyboard focus)"),
        )
        // i18n: Settings > Numbered jump badges (Ctrl+J), description of Auto
        .about(tr!("Hidden in Standard mode, shown in Keyboard Focus Mode.")),
        Choice::new(
            "on",
            // i18n: Settings > Numbered jump badges (Ctrl+J), option name
            tr!("On"),
        )
        // i18n: Settings > Numbered jump badges (Ctrl+J), description of On
        .about(tr!("Always show numbered Ctrl+J jump badges in the sidebar.")),
        Choice::new(
            "off",
            // i18n: Settings > Numbered jump badges (Ctrl+J), option name
            tr!("Off"),
        )
        // i18n: Settings > Numbered jump badges (Ctrl+J), description of Off
        .about(tr!("Never show numbered Ctrl+J jump badges in the sidebar.")),
    ]
}

pub fn double_press_choices() -> Vec<Choice> {
    DOUBLE_PRESS_MS
        .iter()
        .map(|ms| {
            // i18n: Settings > Double-press window, the line beside the usual value (300 ms)
            let about = if *ms == 300 {
                // i18n: Settings, description beside the standard 300 millisecond double-press interval
                tr!("The usual")
            } else {
                String::new()
            };
            Choice::new(ms.to_string(), shown_number(*ms as f64, 1.0, "ms")).about(about)
        })
        .collect()
}
