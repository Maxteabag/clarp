//! The app's settings, registered once: the settings page lists them in
//! this order within their sections, and Ctrl+K reaches every one. A new
//! group of settings can live in a module of its own, added to `register`.

use std::rc::Rc;

use clarp_core::reading_theme::{self, FontOverride};
use clarp_engine::Change;
use clarp_presenter::settings as presenter;
use serde_json::Value;
use slint::Model;

use clarp_core::tr;

pub use clarp_presenter::settings::COORDINATION_LINE;

use clarp_presenter::catalogue::settings_entries as entry;
use super::{Choice, Entry, Setting};
use crate::{App, AppWindow};

pub(super) fn register() -> Vec<Setting> {
    let mut all = Vec::new();
    all.extend(chats());
    all.extend(experiments());
    all.extend(startup());
    all.extend(super::language::register());
    all.extend(appearance());
    all.extend(voice());
    all.extend(notifications());
    all.extend(host());
    all.extend(super::lanes::register());
    all.extend(keyboard());
    // Every other preference (clarp_core::prefs) and the settings file.
    all.extend(super::prefs::register());
    all
}

fn flag(app: &App, key: &str, default: bool) -> bool {
    app.engine.borrow().settings().boolean(key, default)
}

fn store(app: &App, key: &str, value: impl Into<Value>) {
    app.engine.borrow_mut().settings_mut().set(key, value);
}

/// Timestamps and the workspace bar live in the app's preferences too.
fn preference(app: &Rc<App>, key: &str, on: bool, timestamps: bool) {
    {
        let mut prefs = app.prefs.borrow_mut();
        if timestamps {
            prefs.timestamps = on;
        } else {
            prefs.workspace_bar = on;
        }
    }
    store(app, key, on);
    app.rebuild_transcripts();
    app.refresh(&[Change::Panes, Change::Preferences]);
}

fn chats() -> Vec<Setting> {
    vec![
        Setting::toggle(
            entry::TIMESTAMPS,
            "CHATS",
            |app| app.prefs.borrow().timestamps,
            |app, _, on| preference(app, "conversation/timestampsVisible", on, true),
        )
        .default("off"),
        Setting::toggle(
            entry::SHOW_WHEN_READY,
            "CHATS",
            |app| app.engine.borrow().show_when_ready(),
            |app, _, on| app.engine.borrow_mut().set_show_when_ready(on),
        )
        .default("off"),
        Setting::stored_toggle(
            entry::REDUCED_MOTION,
            "APPEARANCE",
            "appearance/reducedMotion",
            false,
        ),
        Setting::choice(
            entry::ACTIVITY,
            "CHATS",
            |_| presenter::activity_options().into_iter().enumerate().map(|(i, (label, about))| Choice::new(i.to_string(), label).about(about)).collect(),
            |app| app.engine.borrow().activity_mode().clamp(0, clarp_core::presentation::HIDE_WHEN_DONE).to_string(),
            |app, _, value| {
                if let Ok(mode) = value.parse() {
                    app.engine.borrow_mut().set_activity_mode(mode);
                }
            },
        )
        .default("0"),
        // Send while working (#920): the connected Host's setting, the same
        // in every app; listed only while that Host offers it. The words are
        // the apps' own; the footer is its description.
        Setting::choice(
            entry::SEND_WHILE_WORKING,
            "CHATS",
            |_| clarp_core::send_while_working::Mode::ALL.iter().map(|m| Choice::new(m.wire(), m.setting_label()).about(m.about())).collect(),
            |app| app.engine.borrow().send_while_working().wire().to_owned(),
            |app, _, value| {
                if let Some(mode) = clarp_core::send_while_working::Mode::from_wire(value) {
                    app.engine.borrow_mut().set_send_while_working(mode);
                }
            },
        )
        .default(clarp_core::send_while_working::Mode::Steer.wire())
        .when(|app| app.engine.borrow().send_while_working_offered()),
        // Default chat view for every chat (#702): explicit Session vs
        // Conversation picker backed by `conversation/cleanChat`. A chat's own
        // choice in its menu still wins. Listed while a Host offers the views.
        Setting::choice(
            entry::CLEAN_CHAT,
            "CHATS",
            |_| {
                vec![
                    Choice::new(
                        clarp_core::chat_view::SESSION,
                        clarp_core::chat_view::label(clarp_core::chat_view::SESSION),
                    )
                    .about(clarp_core::chat_view::session_detail()),
                    Choice::new(
                        clarp_core::chat_view::CONVERSATION,
                        clarp_core::chat_view::label(clarp_core::chat_view::CONVERSATION),
                    )
                    .about(clarp_core::chat_view::conversation_detail()),
                ]
            },
            |app| {
                if app.engine.borrow().clean_chat() {
                    clarp_core::chat_view::CONVERSATION.to_owned()
                } else {
                    clarp_core::chat_view::SESSION.to_owned()
                }
            },
            |app, _, value| {
                let on = value == clarp_core::chat_view::CONVERSATION;
                app.engine.borrow_mut().set_clean_chat(on);
                app.refresh(&[Change::Preferences]);
            },
        )
        .describe_from(|app| {
            if app.engine.borrow().clean_chat() {
                clarp_core::chat_view::conversation_detail()
            } else {
                clarp_core::chat_view::session_detail()
            }
        })
        .default(clarp_core::chat_view::SESSION)
        .when(|app| app.engine.borrow().chat_view_anywhere()),
        // Coordination between agents (`hidden_coordination`, #653): the
        // Host's own setting, written only when the reader flips it.
        Setting::toggle(
            entry::AGENT_MESSAGES,
            "CHATS",
            |app| app.engine.borrow().coordination_shown(),
            |app, _, on| app.engine.borrow_mut().set_coordination_shown(on),
        )
        .when(|app| app.engine.borrow().hidden_coordination()),
        // This device's choice, next to it: the quiet "N messages between
        // agents" line, or nothing at all.
        Setting::toggle(
            entry::AGENT_MESSAGES_LINE,
            "CHATS",
            |app| app.engine.borrow().settings().boolean(COORDINATION_LINE, true),
            |app, _, on| {
                store(app, COORDINATION_LINE, on);
                app.refresh(&[Change::Preferences]);
            },
        )
        .default("on")
        // Listed whenever the Host offers it: a chat's own hide under a
        // Host set to show still draws the line.
        .when(|app| app.engine.borrow().hidden_coordination()),
        // Off, the working row shimmers in the chat and the shortcut bar
        // names the stop key.
        Setting::stored_toggle(
            entry::LIVE_STATUS_LINE,
            "CHATS",
            crate::profile_view::LIVE_STATUS_LINE,
            false,
        ),
        Setting::stored_toggle(
            entry::PLAN_PREFLIGHT_CONTROLS,
            "CHATS",
            crate::profile_view::PLAN_PREFLIGHT_CONTROLS,
            false,
        ),
        Setting::toggle(
            entry::SHOW_QUEUE,
            "CHATS",
            |app| crate::queue_strip::shown(&app.engine.borrow()),
            |app, _, on| crate::queue_strip::set_shown(app, on),
        )
        .default("on"),
        Setting::stored_toggle(
            entry::SEND_ANIMATION,
            "CHATS",
            crate::profile_view::SEND_ANIMATION,
            true,
        ),
        // Device preferences (Maxteabag/clarp#651), never a Host's: shown only
        // once more than one Host is paired (or when already enabled).
        Setting::toggle(
            entry::ALL_HOSTS,
            "CHATS",
            |app| app.engine.borrow().all_hosts(),
            |app, _, on| {
                app.engine.borrow_mut().set_all_hosts(on);
                crate::pump_now(app);
            },
        )
        .default("off")
        .when(|app| {
            let engine = app.engine.borrow();
            engine.saved_hosts().len() > 1 || engine.all_hosts()
        }),
        Setting::toggle(
            entry::HOST_BADGES,
            "CHATS",
            |app| app.engine.borrow().host_badges_setting(),
            |app, _, on| {
                app.engine.borrow_mut().set_host_badges_setting(on);
                crate::pump_now(app);
            },
        )
        .default("on")
        .when(|app| {
            let engine = app.engine.borrow();
            engine.saved_hosts().len() > 1 || engine.all_hosts()
        }),
        // The Host's setting, on Hosts that send live items (§6).
        Setting::toggle(
            entry::TOOL_EXPLANATIONS,
            "CHATS",
            |app| {
                let engine = app.engine.borrow();
                engine.tool_explanations_enabled(engine.selected_session())
            },
            |app, _, on| {
                let now = {
                    let engine = app.engine.borrow();
                    engine.tool_explanations_enabled(engine.selected_session())
                };
                if now != on {
                    crate::commands::toggle_explanations(app);
                }
            },
        )
        .when(|app| app.engine.borrow().tool_explanation_setting()),
    ]
}

fn experiments() -> Vec<Setting> {
    vec![
        Setting::stored_toggle(
            entry::SCROLL_DASHCAM,
            "DIAGNOSTICS",
            crate::scroll_journal::SETTING,
            false,
        ),
        Setting::toggle(
            entry::NARRATION,
            "EXPERIMENTS",
            |app| app.engine.borrow().narrator_enabled(),
            |app, _, on| app.engine.borrow_mut().set_narrator_enabled(on),
        ),
        Setting::choice(
            entry::TOOL_DETAIL,
            "EXPERIMENTS",
            |_| presenter::narrator_detail_choices(),
            |app| app.engine.borrow().narrator_detail_level().clamp(0, 4).to_string(),
            |app, _, value| {
                if let Ok(level) = value.parse() {
                    app.engine.borrow_mut().set_narrator_detail_level(level);
                }
            },
        ),
    ]
}

fn startup() -> Vec<Setting> {
    vec![
        Setting::stored_toggle(
            entry::NEW_AGENT_ON_STARTUP,
            "CHATS",
            "launch/newAgentOnStartup",
            false,
        ),
        Setting::stored_toggle(
            entry::ANONYMOUS_AGENTS,
            "CHATS",
            "launch/anonymousAgents",
            true,
        ),
    ]
}

/// The reading theme's font: the reader's override and what it resolves to.
fn font(app: &App) -> (String, Option<FontOverride>, reading_theme::ResolvedFont, f64) {
    let engine = app.engine.borrow();
    let theme_id = engine.reading_theme();
    let theme = reading_theme::theme(&theme_id);
    let chosen = engine.font_override(&theme_id);
    let resolved = crate::view::resolved_font(theme, chosen.as_ref());
    let theme_size = theme.get("fontPixelSize").and_then(Value::as_f64).unwrap_or(15.0);
    (theme_id, chosen, resolved, theme_size)
}

/// The reading theme's font size: `None` is the theme's own (the family
/// the reader chose stays).
fn set_font_size(app: &App, size: Option<f64>) {
    let (theme_id, chosen, ..) = font(app);
    let family = chosen.map(|c| c.family).unwrap_or_default();
    let next = (size.is_some() || !family.is_empty()).then_some(FontOverride { family, size });
    app.engine.borrow_mut().set_font_override(&theme_id, next);
}

fn appearance() -> Vec<Setting> {
    vec![
        Setting::toggle(
            entry::NAV_RAIL,
            "APPEARANCE",
            |app| clarp_core::prefs::nav_rail_visible(app.engine.borrow().settings()),
            |app, window, on| {
                let is_default = on == clarp_core::prefs::keyboard_focus(app.engine.borrow().settings());
                if is_default {
                    app.engine.borrow_mut().settings_mut().remove("appearance/navRail");
                } else {
                    store(app, "appearance/navRail", on);
                }
                window.set_nav_rail_visible(on);
            },
        )
        .default("off"),
        Setting::toggle(
            entry::EXPLORER,
            "APPEARANCE",
            |app| app.window.upgrade().is_some_and(|w| w.get_sidebar_visible()),
            |app, window, on| {
                if window.get_sidebar_visible() != on && !crate::commands::run(app, window, "sidebar") {
                    eprintln!("clarp-slint: the explorer could not change");
                }
            },
        )
        .default("on"),
        Setting::stored_toggle(
            entry::COMPACT_EXPLORER,
            "APPEARANCE",
            "explorer/compact",
            false,
        )
        .then(|app, window| {
            let compact = flag(app, "explorer/compact", false);
            window.set_explorer_compact(compact);
            app.compact_width_initialized.set(false);
            if compact && app.chats.row_count() > 0 {
                let chats: Vec<crate::ChatRow> = app.chats.iter().collect();
                let next_width = crate::app::refresh::compact_width(
                    window,
                    &chats,
                    crate::avatar_view::sizes(app).compact,
                );
                if (window.get_explorer_compact_width() - next_width).abs() >= 0.5 {
                    window.set_explorer_compact_width(next_width);
                }
                app.compact_width_initialized.set(true);
            }
            crate::avatar_view::remake();
        }),
        Setting::choice(
            entry::AVATAR_SIZE,
            "APPEARANCE",
            |_| {
                crate::avatar_view::CHOICES
                    .iter()
                    .map(|(id, label, sizes)| {
                        // i18n: Settings > Agent picture size, an option; {0} is the size's name (Small, Medium, Large), {1} its size in pixels
                        let shown = tr!("{0} · {1} px", presenter::avatar_size_name(id, label), sizes.row);
                        // i18n: Settings > Agent picture size, the line under an option; {0} and {1} are sizes in pixels in the normal and the compact explorer
                        Choice::new(*id, shown).about(tr!("{0} px in the explorer, {1} px compact", sizes.row, sizes.compact))
                    })
                    .collect()
            },
            |app| crate::avatar_view::current(app).to_owned(),
            |app, window, value| crate::avatar_view::set(app, window, Some(value), 0),
        )
        .default("medium"),
        Setting::stored_toggle(
            entry::LIVE_PREVIEW,
            "KEYBOARD",
            "explorer/livePreview",
            false,
        )
        .then(|_, _| crate::explorer_nav::cancel_preview()),
        Setting::toggle(
            entry::WORKSPACE_BAR,
            "APPEARANCE",
            |app| app.prefs.borrow().workspace_bar,
            |app, _, on| preference(app, "appearance/workspaceBar", on, false),
        )
        .default("on"),
        Setting::toggle(
            entry::SHORTCUT_BAR,
            "APPEARANCE",
            |app| {
                let engine = app.engine.borrow();
                let settings = engine.settings();
                settings.get("appearance/shortcutsVisible").and_then(Value::as_bool).unwrap_or_else(|| clarp_core::prefs::keyboard_focus(settings))
            },
            |app, window, on| {
                store(app, "appearance/shortcutsVisible", on);
                window.set_shortcuts_visible(on);
            },
        ),
        Setting::stored_toggle(
            entry::MINIMAL_UI,
            "APPEARANCE",
            "appearance/minimalUi",
            false,
        )
        .then(|app, window| window.set_minimal_ui(flag(app, "appearance/minimalUi", false))),
        Setting::choice(
            entry::READING_THEME,
            "APPEARANCE",
            |_| {
                reading_theme::themes()
                    .iter()
                    .map(|theme| {
                        let text = |key: &str| theme.get(key).and_then(Value::as_str).unwrap_or_default().to_owned();
                        Choice::new(text("id"), format!("{} · {}", reading_theme::local(&text("label")), crate::view::theme_font(theme))).about(reading_theme::local(&text("detail")))
                    })
                    .collect()
            },
            |app| app.engine.borrow().reading_theme(),
            |app, _, value| app.engine.borrow_mut().set_reading_theme(value),
        )
        .default(reading_theme::default_theme_id()),
        Setting::action(entry::THEME_STUDIO, "APPEARANCE", crate::studio::open),
        // The picker shows the font in the chat, so it opens over the chats.
        Setting::action(
            entry::FONT,
            "APPEARANCE",
            crate::font_view::open,
        )
        .detail(|app| {
            let (_, chosen, font, _) = font(app);
            presenter::format_font_detail(chosen.as_ref(), &font)
        }),
        // From the theme's own size, + is one pixel larger; Delete goes back to it.
        Setting::number(
            entry::FONT_SIZE,
            "APPEARANCE",
            |app| {
                let (_, chosen, _, theme_size) = font(app);
                chosen.and_then(|c| c.size).unwrap_or(theme_size)
            },
            |app, _, size| set_font_size(app, Some(size)),
            presenter::FONT_SIZE_MIN,
            presenter::FONT_SIZE_MAX,
            1.0,
            "px",
        )
        .detail(|app| {
            let (_, chosen, _, theme_size) = font(app);
            presenter::format_font_size_detail(chosen.as_ref(), theme_size)
        })
        .reset_with(|app, _| set_font_size(app, None)),
        Setting::action(
            entry::RESET_FONT,
            "APPEARANCE",
            |app, _| {
                let theme = app.engine.borrow().reading_theme();
                app.engine.borrow_mut().set_font_override(&theme, None);
            },
        )
        .detail(|app| {
            let (theme_id, chosen, _, theme_size) = font(app);
            let theme = reading_theme::theme(&theme_id);
            presenter::format_reset_font_detail(chosen.is_some(), &crate::view::theme_font(theme), theme_size)
        }),
        // The whole window's scale (the chats with it): a number from where
        // it is, Ctrl+Alt+PageUp / PageDown a step, kept as a preference.
        Setting::number(
            entry::UI_SCALE,
            "APPEARANCE",
            |app| clarp_core::prefs::number_of(app.engine.borrow().settings(), "uiscale"),
            |app, window, scale| crate::look::set_pref(app, window, "uiscale", &super::number_text(scale, 0.05)),
            0.5,
            3.0,
            0.05,
            "",
        )
        .detail(|app| super::shown_number((clarp_core::prefs::number_of(app.engine.borrow().settings(), "uiscale") * 100.0).round(), 1.0, "%"))
        .default("1.15"),
    ]
}

fn tts(app: &App, key: &str) -> String {
    app.engine.borrow().tts_provider_status().get(key).and_then(Value::as_str).unwrap_or_default().to_owned()
}

fn voice() -> Vec<Setting> {
    vec![
        Setting::toggle(
            entry::SPOKEN_REPLIES,
            "VOICE & AUDIO",
            |app| !app.engine.borrow().muted(),
            |app, _, on| app.engine.borrow_mut().set_muted(!on),
        )
        .default("off"),
        Setting::choice(
            entry::VOICE_PROVIDER,
            "VOICE & AUDIO",
            |app| presenter::tts_provider_choices(app.engine.borrow().tts_provider_status(), false),
            |app| tts(app, "provider"),
            |app, _, value| {
                let fallback = tts(app, "fallback");
                app.engine.borrow_mut().set_tts_providers(value, &fallback, "");
            },
        )
        .detail(|app| presenter::format_tts_provider_detail(app.engine.borrow().tts_provider_status())),
        Setting::choice(
            entry::VOICE_FALLBACK,
            "VOICE & AUDIO",
            |app| presenter::tts_provider_choices(app.engine.borrow().tts_provider_status(), true),
            |app| Some(tts(app, "fallback")).filter(|f| !f.is_empty()).unwrap_or_else(|| "none".into()),
            |app, _, value| {
                let provider = tts(app, "provider");
                app.engine.borrow_mut().set_tts_providers(&provider, value, "");
            },
        ),
        Setting::choice(
            entry::TRANSCRIPTION_ENGINE,
            "VOICE & AUDIO",
            |app| {
                let engine = app.engine.borrow();
                presenter::transcription_engine_choices(
                    engine.parsed_transcription_capabilities(),
                    engine.transcription_features().gemini,
                )
            },
            |app| app.engine.borrow().parsed_transcription_capabilities().engine.clone(),
            |app, _, value| {
                app.engine.borrow_mut().set_transcription_engine(value);
            },
        )
        .detail(|app| {
            presenter::format_transcription_engine_detail(
                app.engine.borrow().parsed_transcription_capabilities(),
            )
        })
        .when(|app| {
            let engine = app.engine.borrow();
            let caps = engine.parsed_transcription_capabilities();
            !caps.models.is_empty() || (engine.transcription_features().gemini && caps.available)
        }),
        Setting::toggle(
            entry::LIVE_TRANSCRIPTION,
            "VOICE & AUDIO",
            |app| app.engine.borrow().parsed_transcription_capabilities().live_streaming_enabled,
            |app, _, on| app.engine.borrow_mut().set_live_streaming_enabled(on),
        )
        .when(|app| {
            let engine = app.engine.borrow();
            engine.transcription_features().live
                || engine.parsed_transcription_capabilities().live_streaming_supported
        }),
    ]
}

/// The NOTIFICATIONS section: the Host's switch per event (Host feature
/// `notification_events`), the owner's choice for every contact kept on
/// the Host so every device agrees, listed only while the Host keeps them
/// and names the event; then this computer's popups, their sound and
/// pausing the phone while here.
fn notifications() -> Vec<Setting> {
    use clarp_core::notify_events::{EVENT_IDS, event_about, event_label, text};
    // The registry's words (Ctrl+K's search) are made once; the page says
    // each in the app's language when it draws it.
    let once = |words: String| -> &'static str { Box::leak(words.into_boxed_str()) };
    EVENT_IDS
        .iter()
        .map(|&id| {
            let on = move |app: &App| app.engine.borrow().notification_settings().and_then(|s| s.event(id)).is_some_and(|e| e.on);
            Setting::toggle(
                Entry { id: presenter::event_setting_id(id), label: once(event_label(id)), description: once(event_about(id)), aliases: EVENT_ALIASES, group: "notifications", actions: &[] },
                "NOTIFICATIONS",
                on,
                move |app, _, on| app.engine.borrow_mut().set_notification_event(id, on),
            )
            .when(move |app| app.engine.borrow().notification_settings().is_some_and(|s| s.event(id).is_some()))
            .label_from(move |_| event_label(id))
            .describe_from(move |_| event_about(id))
        })
        .chain([
            // This computer's own switches, after the Host's.
            Setting::stored_toggle(
                entry::DESKTOP_NOTIFICATIONS,
                "NOTIFICATIONS",
                "notifications/replies",
                true,
            )
            .label_from(|_| text("notify.settings.desktop"))
            .describe_from(|_| text("notify.settings.desktop.detail")),
            Setting::stored_toggle(
                entry::NOTIFICATION_SOUND,
                "NOTIFICATIONS",
                "notifications/sound",
                false,
            )
            .label_from(|_| text("notify.settings.sound"))
            .describe_from(|_| text("notify.settings.sound.detail")),
            Setting::stored_toggle(
                entry::PAUSE_MOBILE_PUSH,
                "NOTIFICATIONS",
                "notifications/pauseMobileWhileDesktopActive",
                true,
            ),
        ])
        .collect()
}

/// Words every event switch answers to.
const EVENT_ALIASES: &[&str] = &["notifications", "notify", "alerts", "popups", "push", "per event"];

fn run_command(action: &'static str) -> impl Fn(&Rc<App>, &AppWindow) {
    move |app, window| {
        if !crate::commands::run(app, window, action) {
            eprintln!("clarp-slint: {action} is not available yet");
        }
    }
}

fn host() -> Vec<Setting> {
    vec![
        Setting::action(
            entry::CONNECTION,
            "HOST",
            run_command("connection"),
        )
        .label_from(|app| {
            let engine = app.engine.borrow();
            if engine.server_name().is_empty() { "Pod Host".to_owned() } else { engine.server_name().to_owned() }
        })
        .detail(|app| {
            let engine = app.engine.borrow();
            format!("{}  ·  {}", engine.base_url(), engine.connection_state())
        }),
        Setting::action(
            entry::ORCHESTRATOR,
            "HOST",
            run_command("orchestrator"),
        )
        .when(|app| !app.engine.borrow().is_managed_host())
        // i18n: Settings > Host, the auto-routing row's label (noun): routes messages to the best-matching agent
        .label_from(|_| tr!("Auto-routing"))
        // i18n: Settings > Host, the auto-routing row's value, a button-like word (verb): opens the auto-routing settings
        .detail(|_| tr!("verb" => "Open")),
        Setting::action(
            entry::LOADED_SKILLS,
            "SKILLS & TOOLS",
            run_command("loaded-skills"),
        )
        .detail(|app| {
            let engine = app.engine.borrow();
            let count = engine.loaded_skills_count_for_session(engine.selected_session());
            if count > 0 {
                // i18n: Settings > Connected Host > Skills & Tools, count of loaded skills and MCP servers; {} is the count
                tr!("{} loaded", count)
            } else {
                // i18n: Settings > Connected Host > Skills & Tools, action button label to open the inspector (verb)
                tr!("verb" => "Open")
            }
        }),
        Setting::toggle(
            entry::SHARED_FILESYSTEM,
            "ALL SETTINGS",
            |app| app.engine.borrow().shared_filesystem(),
            |app, _, on| app.engine.borrow_mut().set_shared_filesystem(on),
        ),
    ]
}

fn keyboard() -> Vec<Setting> {
    vec![
        Setting::choice(
            entry::INTERACTION_MODE,
            "KEYBOARD",
            |_| presenter::interaction_mode_choices(),
            |app| clarp_core::prefs::choice_of(app.engine.borrow().settings(), "interactionmode"),
            |app, window, value| crate::look::set_pref(app, window, "interactionmode", value),
        )
        .default("standard"),
        Setting::choice(
            entry::IN_PANEL_WEBVIEW,
            "BEHAVIOUR",
            |_| presenter::in_panel_webview_choices(),
            |app| clarp_core::prefs::choice_of(app.engine.borrow().settings(), "inpanelwebview"),
            |app, window, value| crate::look::set_pref(app, window, "inpanelwebview", value),
        )
        .default("auto"),
        Setting::choice(
            entry::ATTENTION_NUMBERS,
            "KEYBOARD",
            |_| presenter::attention_numbers_choices(),
            |app| clarp_core::prefs::choice_of(app.engine.borrow().settings(), "attentionnumbers"),
            |app, window, value| crate::look::set_pref(app, window, "attentionnumbers", value),
        )
        .default("auto"),
        Setting::choice(
            entry::DOUBLE_PRESS,
            "KEYBOARD",
            |_| presenter::double_press_choices(),
            |app| {
                let setting = app.engine.borrow().settings().get("keymap/doublePressMs").and_then(Value::as_i64);
                crate::keymap::double_press_window(setting).as_millis().to_string()
            },
            |app, _, value| match value.parse::<i64>() {
                Ok(ms) => store(app, "keymap/doublePressMs", ms),
                Err(error) => eprintln!("clarp-slint: not a double-press window {value}: {error}"),
            },
        )
        .default("300"),
        Setting::action(
            entry::KEY_BINDINGS,
            "KEYBOARD",
            run_command("edit-keymap"),
        )
        .detail(|app| {
            let overrides = crate::commands::overrides_of(&app.engine.borrow());
            crate::keymap::shown("pane", "edit-keymap", &overrides).unwrap_or_default()
        }),
        Setting::action(
            entry::COMMAND_PALETTE,
            "KEYBOARD",
            run_command("switcher"),
        )
        .detail(|app| {
            let overrides = crate::commands::overrides_of(&app.engine.borrow());
            crate::keymap::shown("pane", "switcher", &overrides).unwrap_or_default()
        }),
    ]
}
