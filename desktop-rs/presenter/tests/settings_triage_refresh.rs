use std::collections::{HashMap, HashSet};

use chrono::{Local, TimeZone, Timelike};
use clarp_core::hosts::SavedHost;
use clarp_core::reading_theme::{FontOverride, ResolvedFont};
use clarp_core::roster::AgentRow;
use clarp_engine::Change;
use clarp_presenter::ports::SavedHostsPort;
use clarp_presenter::refresh::{
    RefreshPlan, change_names, compute_ancestor_chains, compute_compact_width, project_saved_hosts,
};
use clarp_presenter::settings::{
    as_typed, detail_level_name, event_setting_id, format_font_detail, format_font_size_detail,
    format_reset_font_detail, format_tts_provider_detail, near, number_text, score, section_title,
    shown_number, stepped, steps, tts_provider_choices,
};
use clarp_presenter::triage::{
    Kind, Snooze, counts_from, holds, in_scope, kind, label, later_today, presets, until_for,
};
use serde_json::json;

fn agent_row(session: &str) -> AgentRow {
    AgentRow {
        session: session.into(),
        ..AgentRow::default()
    }
}

// ---- Triage tests -----------------------------------------------------------

#[test]
fn triage_classifies_chats_and_counts_top_level_only() {
    let none = HashSet::new();
    let working = AgentRow { busy: true, unread: true, ..agent_row("a") };
    assert_eq!(kind(&working, &none, false), Kind::Working);
    assert_eq!(kind(&working, &none, true), Kind::Working);

    let unread = AgentRow { unread: true, ..agent_row("b") };
    assert_eq!(kind(&unread, &none, false), Kind::NeedsYou);
    assert_eq!(kind(&unread, &none, true), Kind::Snoozed);

    let waiting = AgentRow { state: "waiting".into(), ..agent_row("c") };
    assert_eq!(kind(&waiting, &none, false), Kind::NeedsYou);

    let decided: HashSet<String> = ["d".to_owned()].into();
    assert_eq!(kind(&agent_row("d"), &decided, false), Kind::NeedsYou);
    assert_eq!(kind(&agent_row("e"), &none, false), Kind::Done);
    assert!(in_scope("all", &agent_row("e"), &none, false));
    assert!(!in_scope("needs-you", &unread, &none, true));
    assert!(in_scope("snoozed", &working, &none, true));

    let helper = AgentRow {
        busy: true,
        parent_agent_id: "parent".into(),
        agent_role: "helper".into(),
        helper_chat: true,
        ..agent_row("h1")
    };
    let rows = vec![working, unread, waiting, helper];
    let snoozes = HashMap::from([("b".into(), "18:00".into())]);
    assert_eq!(counts_from(&rows, &none, &snoozes), (1, 1, 1));
}

#[test]
fn triage_snooze_hold_and_later_today_boundaries() {
    clarp_core::i18n::set_current("en");
    let timed = Snooze { until: 1_000, message: "old".into() };
    assert!(holds(&timed, "new", 999));
    assert!(!holds(&timed, "old", 1_000));

    let next = Snooze { until: 0, message: "old".into() };
    assert!(holds(&next, "old", i64::MAX));
    assert!(!holds(&next, "new", 0));
    assert_eq!(label(&next), "next message");
    assert_eq!(until_for("message"), 0);

    let at = |h, m| Local.with_ymd_and_hms(2026, 11, 26, h, m, 0).single().unwrap();
    assert_eq!(later_today(at(9, 10)).map(|t| t.hour()), Some(18));
    assert_eq!(later_today(at(16, 20)).map(|t| (t.hour(), t.minute())), Some((20, 0)));
    assert_eq!(later_today(at(21, 5)), None);
    assert!(presets(true).first().is_some_and(|(v, _)| v == "wake"));
    assert!(!presets(false).iter().any(|(v, _)| v == "wake"));
}

// ---- Settings search, stepping & formatters tests ---------------------------

#[test]
fn settings_search_ranking_and_typo_tolerance() {
    let exact = score("theme", "Reading theme", &["colours"], "Colors and typeface").unwrap();
    let alias = score("colours", "Reading theme", &["colours"], "Colors and typeface").unwrap();
    let desc = score("typeface", "Reading theme", &["colours"], "Colors and typeface").unwrap();
    let typo = score("reding", "Reading theme", &["colours"], "Colors and typeface").unwrap();
    assert!(exact > alias && alias > desc && desc > typo);
    assert!(exact >= as_typed("theme"));
    assert!(typo < as_typed("reding"));
    assert!(near("reding", "reading"));
    assert!(!near("ab", "abc"));
    assert_eq!(score("nonexistent", "Reading theme", &[], "Desc"), None);
}

#[test]
fn settings_numeric_stepping_and_detail_formatters() {
    clarp_core::i18n::set_current("en");
    assert_eq!(stepped(1.15, 1, 0.5, 3.0, 0.05), 1.2);
    assert_eq!(stepped(3.0, 5, 0.5, 3.0, 0.05), 3.0);
    assert_eq!(number_text(1.2, 0.05), "1.20");
    assert_eq!(shown_number(15.0, 1.0, "px"), "15 px");
    assert_eq!(shown_number(115.0, 1.0, "%"), "115%");
    assert_eq!(steps(1.0, 2.0, 0.5, 1.25), vec![1.0, 1.25, 1.5, 2.0]);

    assert_eq!(detail_level_name(0, "Dev"), "Developer");
    assert_eq!(detail_level_name(4, "G"), "Simple");
    assert_eq!(section_title("VOICE & AUDIO"), "VOICE & AUDIO");
    assert_eq!(event_setting_id("needs_you"), "notify-needs-you");
    assert_eq!(event_setting_id("future"), "notify-event");

    let resolved = ResolvedFont {
        family: "Inter".into(),
        size: 15.0,
        missing: None,
    };
    assert_eq!(format_font_detail(None, &resolved), "Inter · 15 px · theme default");
    let chosen = FontOverride { family: "JetBrains Mono".into(), size: Some(16.0) };
    assert_eq!(format_font_detail(Some(&chosen), &resolved), "Inter · 15 px · your choice");
    assert_eq!(format_font_size_detail(Some(&chosen), 15.0), "16 px");
    assert_eq!(format_font_size_detail(None, 15.0), "15 px · theme default");
    assert_eq!(format_reset_font_detail(false, "Inter", 15.0), "Already the theme default");
    assert_eq!(format_reset_font_detail(true, "Inter", 15.0), "Back to Inter · 15 px");

    let tts = json!({
        "provider": "kokoro",
        "providers": [{"id": "kokoro", "name": "Kokoro Local"}, {"id": "cloud", "label": "Cloud TTS"}]
    })
    .as_object()
    .unwrap()
    .clone();
    assert_eq!(tts_provider_choices(&tts, true).len(), 3);
    assert_eq!(format_tts_provider_detail(&tts), "Kokoro Local");
}

#[test]
fn settings_clutter_cut_removes_duplicate_vim_and_collapses_theme_colors_and_advanced() {
    use clarp_presenter::settings_layout::{
        DISCLOSURE_APPEARANCE_LAYOUT, DISCLOSURE_AUDIO_ADVANCED, DISCLOSURE_CHATS_ADVANCED,
        DISCLOSURE_CLIENT_ADVANCED, DISCLOSURE_HOST_ADVANCED, DISCLOSURE_KEYBOARD_ADVANCED,
        DISCLOSURE_READING_ADVANCED, DISCLOSURE_THEME_COLORS, SettingPlacement, disclosure_copy,
        disclosure_detail, is_credential_sub_visible, placement_for, section_in_category,
    };

    clarp_core::i18n::set_current("en");

    // DESK-068: duplicate Vim mode is omitted; single Keyboard Focus Mode (Vim) stays primary.
    assert_eq!(placement_for("vim", "BEHAVIOUR"), SettingPlacement::Omitted);
    assert_eq!(placement_for("interaction-mode", "KEYBOARD"), SettingPlacement::Primary);
    let mode_choices = clarp_presenter::settings::interaction_mode_choices();
    assert_eq!(mode_choices.len(), 2);
    assert!(mode_choices[1].label.contains("Vim"));
    assert!(mode_choices[1].description.contains("Vim"));

    // DESK-025 / DESK-029 / DESK-035 / DESK-077 / DESK-012 omitted from Settings UI.
    for omitted in ["explorer", "reset-font", "command-palette", "workspace-bar", "send-animation"] {
        assert_eq!(placement_for(omitted, "APPEARANCE"), SettingPlacement::Omitted, "{omitted}");
    }

    // DESK-055: all 20 raw hex theme colour tokens sit behind collapsed Customize theme colors disclosure.
    let color_ids = [
        "color.text", "color.window", "color.raised", "color.sunken", "color.control",
        "color.hover", "color.border", "color.rule", "color.chrometext", "color.muted",
        "color.faint", "color.accent", "color.accenttext", "color.focus", "color.bubble",
        "color.link", "color.success", "color.warning", "color.danger", "color.dangersurface",
    ];
    assert_eq!(color_ids.len(), 20);
    for id in color_ids {
        assert_eq!(
            placement_for(id, "COLOURS"),
            SettingPlacement::Collapsed(DISCLOSURE_THEME_COLORS),
            "{id}"
        );
    }

    // DESK-071 / DESK-072 / DESK-074 / DESK-078 / DESK-079 under collapsed Client Advanced.
    for id in [
        "shared-filesystem",
        "credentialsbackend",
        "credentialscommand",
        "credentialsfile",
        "scroll-dashcam",
        "pref-edit-file",
        "pref-export",
        "pref-import",
        "pref-reset-all",
    ] {
        assert_eq!(
            placement_for(id, "ALL SETTINGS"),
            SettingPlacement::Collapsed(DISCLOSURE_CLIENT_ADVANCED),
            "{id}"
        );
    }
    // Host-side kept processes stay behind collapsed Host Advanced.
    assert_eq!(
        placement_for("kept-tool-1", "KEPT PROCESSES"),
        SettingPlacement::Collapsed(DISCLOSURE_HOST_ADVANCED)
    );
    assert!(section_in_category("DIAGNOSTICS", "client"));

    // DESK-071: conditional credential sub-fields.
    assert!(!is_credential_sub_visible("credentialsfile", "keyring"));
    assert!(!is_credential_sub_visible("credentialscommand", "keyring"));
    assert!(is_credential_sub_visible("credentialsfile", "file"));
    assert!(!is_credential_sub_visible("credentialscommand", "file"));
    assert!(!is_credential_sub_visible("credentialsfile", "command"));
    assert!(is_credential_sub_visible("credentialscommand", "command"));
    assert!(is_credential_sub_visible("credentialsstorecommand", "command"));
    assert!(is_credential_sub_visible("credentialsremovecommand", "command"));

    // Other disclosure groups are wired and localized.
    assert_eq!(placement_for("nav-rail", "APPEARANCE"), SettingPlacement::Collapsed(DISCLOSURE_APPEARANCE_LAYOUT));
    assert_eq!(placement_for("radius", "LAYOUT"), SettingPlacement::Collapsed(DISCLOSURE_READING_ADVANCED));
    assert_eq!(placement_for("voice-fallback", "VOICE & AUDIO"), SettingPlacement::Collapsed(DISCLOSURE_AUDIO_ADVANCED));
    assert_eq!(placement_for("double-press", "KEYBOARD"), SettingPlacement::Collapsed(DISCLOSURE_KEYBOARD_ADVANCED));
    assert_eq!(placement_for("in-panel-webview", "BEHAVIOUR"), SettingPlacement::Collapsed(DISCLOSURE_CHATS_ADVANCED));

    let (title, desc) = disclosure_copy(DISCLOSURE_THEME_COLORS);
    assert_eq!(title, "Customize theme colors…");
    assert!(!desc.is_empty());
    assert_eq!(disclosure_detail(DISCLOSURE_THEME_COLORS, 20, false), "20 colors");
    assert_eq!(disclosure_detail(DISCLOSURE_THEME_COLORS, 20, true), "Hide");
    assert_eq!(disclosure_detail(DISCLOSURE_CLIENT_ADVANCED, 8, false), "8 settings");
    assert_eq!(disclosure_detail(DISCLOSURE_HOST_ADVANCED, 5, false), "5 settings");
}

#[test]
fn settings_client_vs_host_scope_classification_and_categories() {
    use clarp_presenter::settings_layout::{
        DISCLOSURE_CLIENT_ADVANCED, DISCLOSURE_HOST_ADVANCED, SCOPE_CLIENT, SCOPE_HOST,
        SettingScope, disclosure_copy, disclosure_section, disclosures_for_section, scope_for,
        section_in_scope_category, sections_for_scope,
    };

    clarp_core::i18n::set_current("en");

    // Scope wire round-trip and search badges.
    assert_eq!(SettingScope::from_wire("client"), SettingScope::Client);
    assert_eq!(SettingScope::from_wire("host"), SettingScope::Host);
    assert_eq!(SettingScope::from_wire(""), SettingScope::Client);
    assert_eq!(SettingScope::Client.wire(), SCOPE_CLIENT);
    assert_eq!(SettingScope::Host.wire(), SCOPE_HOST);
    assert_eq!(SettingScope::Client.badge_label(), "Client");
    assert_eq!(SettingScope::Host.badge_label(), "Host");

    // Client-local settings (`settings.json`, keymap, local credentials, shared-fs override).
    for (id, section) in [
        ("timestamps", "CHATS"),
        ("show-when-ready", "CHATS"),
        ("activity", "CHATS"),
        ("clean-chat", "CHATS"),
        ("agent-messages-line", "CHATS"),
        ("all-hosts", "CHATS"),
        ("host-badges", "CHATS"),
        ("new-agent-on-startup", "CHATS"),
        ("anonymous-agents", "CHATS"),
        ("narration", "EXPERIMENTS"),
        ("tool-detail", "EXPERIMENTS"),
        ("reading-theme", "APPEARANCE"),
        ("font", "APPEARANCE"),
        ("font-size", "APPEARANCE"),
        ("language", "APPEARANCE"),
        ("color.text", "COLOURS"),
        ("spoken-replies", "VOICE & AUDIO"),
        ("desktop-notifications", "NOTIFICATIONS"),
        ("notification-sound", "NOTIFICATIONS"),
        ("pause-mobile-push", "NOTIFICATIONS"),
        ("interaction-mode", "KEYBOARD"),
        ("double-press", "KEYBOARD"),
        ("key-bindings", "KEYBOARD"),
        ("shared-filesystem", "ALL SETTINGS"),
        ("shared-filesystem", "HOST"),
        ("credentialsbackend", "ALL SETTINGS"),
        ("credentialsfile", "HOST"),
        ("scroll-dashcam", "DIAGNOSTICS"),
        ("pref-edit-file", "ALL SETTINGS"),
        ("pref-export", "ALL SETTINGS"),
        ("pref-import", "ALL SETTINGS"),
        ("pref-reset-all", "ALL SETTINGS"),
    ] {
        assert_eq!(scope_for(id, section), SettingScope::Client, "{id} in {section}");
    }

    // Host-wide settings & server status (calls Host REST API or reflects connected Host).
    for (id, section) in [
        ("send-while-working", "CHATS"),
        ("agent-messages", "CHATS"),
        ("tool-explanations", "CHATS"),
        ("voice-provider", "VOICE & AUDIO"),
        ("voice-fallback", "VOICE & AUDIO"),
        ("transcription-engine", "VOICE & AUDIO"),
        ("live-transcription", "VOICE & AUDIO"),
        ("notify-reply", "NOTIFICATIONS"),
        ("notify-needs-you", "NOTIFICATIONS"),
        ("notify-failed", "NOTIFICATIONS"),
        ("notify-job-done", "NOTIFICATIONS"),
        ("connection", "HOST"),
        ("orchestrator", "HOST"),
        ("kept-tool-1", "KEPT PROCESSES"),
        ("kept-most", "KEPT PROCESSES"),
        ("kept-memory", "KEPT PROCESSES"),
        ("kept-idle", "KEPT PROCESSES"),
        ("", "HOST STATUS"),
    ] {
        assert_eq!(scope_for(id, section), SettingScope::Host, "{id} in {section}");
    }

    // Section ordering per scope.
    assert_eq!(sections_for_scope(SettingScope::Host)[0], "HOST");
    assert!(sections_for_scope(SettingScope::Host).contains(&"HOST STATUS"));
    assert!(sections_for_scope(SettingScope::Host).contains(&"KEPT PROCESSES"));
    assert!(!sections_for_scope(SettingScope::Host).contains(&"APPEARANCE"));
    assert!(!sections_for_scope(SettingScope::Host).contains(&"ABOUT"));

    assert_eq!(sections_for_scope(SettingScope::Client)[0], "CHATS");
    assert!(sections_for_scope(SettingScope::Client).contains(&"APPEARANCE"));
    assert!(sections_for_scope(SettingScope::Client).contains(&"ALL SETTINGS"));
    assert!(sections_for_scope(SettingScope::Client).contains(&"ABOUT"));
    assert!(!sections_for_scope(SettingScope::Client).contains(&"HOST STATUS"));
    assert!(!sections_for_scope(SettingScope::Client).contains(&"KEPT PROCESSES"));

    // Category filtering per scope.
    assert!(section_in_scope_category(SettingScope::Client, "CHATS", "chats"));
    assert!(section_in_scope_category(SettingScope::Client, "APPEARANCE", "appearance"));
    assert!(section_in_scope_category(SettingScope::Client, "TYPOGRAPHY", "reading"));
    assert!(section_in_scope_category(SettingScope::Client, "VOICE & AUDIO", "audio"));
    assert!(section_in_scope_category(SettingScope::Client, "NOTIFICATIONS", "audio"));
    assert!(section_in_scope_category(SettingScope::Client, "KEYBOARD", "keyboard"));
    assert!(section_in_scope_category(SettingScope::Client, "ALL SETTINGS", "client"));
    assert!(section_in_scope_category(SettingScope::Client, "DIAGNOSTICS", "client"));
    assert!(section_in_scope_category(SettingScope::Client, "ABOUT", "client"));
    assert!(!section_in_scope_category(SettingScope::Client, "HOST STATUS", "client"));

    assert!(section_in_scope_category(SettingScope::Host, "HOST", "processes"));
    assert!(section_in_scope_category(SettingScope::Host, "KEPT PROCESSES", "processes"));
    assert!(!section_in_scope_category(SettingScope::Host, "HOST STATUS", "processes"));
    assert!(section_in_scope_category(SettingScope::Host, "CHATS", "chats"));
    assert!(section_in_scope_category(SettingScope::Host, "NOTIFICATIONS", "chats"));
    assert!(section_in_scope_category(SettingScope::Host, "VOICE & AUDIO", "speech"));
    assert!(section_in_scope_category(SettingScope::Host, "HOST STATUS", "status"));
    assert!(!section_in_scope_category(SettingScope::Host, "HOST", "status"));

    // Split disclosures live on their respective sections with non-empty localized copy.
    assert_eq!(disclosure_section(DISCLOSURE_CLIENT_ADVANCED), "ALL SETTINGS");
    assert_eq!(disclosure_section(DISCLOSURE_HOST_ADVANCED), "KEPT PROCESSES");
    assert_eq!(disclosures_for_section("ALL SETTINGS"), &[DISCLOSURE_CLIENT_ADVANCED]);
    assert_eq!(disclosures_for_section("KEPT PROCESSES"), &[DISCLOSURE_HOST_ADVANCED]);
    let (client_title, client_desc) = disclosure_copy(DISCLOSURE_CLIENT_ADVANCED);
    let (host_title, host_desc) = disclosure_copy(DISCLOSURE_HOST_ADVANCED);
    assert!(!client_title.is_empty() && !client_desc.is_empty());
    assert!(!host_title.is_empty() && !host_desc.is_empty());
}

// ---- Hot-path RefreshPlan & sidebar projection tests ------------------------

#[test]
fn refresh_plan_keeps_streaming_live_and_conversation_ticks_off_heavy_paths() {
    // Background session streaming: zero dirty chrome or list flags.
    let bg_live = RefreshPlan::classify(&[Change::Live("other-chat".into())], "active-chat", false);
    assert!(!bg_live.chats_changed);
    assert!(!bg_live.rooms_changed);
    assert!(!bg_live.archived_changed);
    assert!(!bg_live.connection_chrome);
    assert!(!bg_live.selected_name);
    assert!(!bg_live.hints_for_pane);
    assert!(!bg_live.look_prefs);
    assert!(!bg_live.settings_page);
    assert!(!bg_live.artifacts_panel);

    // Active session streaming: only pane hints fire, zero list/chrome/look rebuilds.
    let active_live = RefreshPlan::classify(&[Change::Live("active-chat".into())], "active-chat", false);
    assert!(active_live.hints_for_pane);
    assert!(!active_live.chats_changed);
    assert!(!active_live.rooms_changed);
    assert!(!active_live.archived_changed);
    assert!(!active_live.connection_chrome);
    assert!(!active_live.selected_name);
    assert!(!active_live.look_prefs);

    // Active conversation update: updates artifacts panel & conversation error, never sidebar lists.
    let conv = RefreshPlan::classify(&[Change::Conversation("active-chat".into())], "active-chat", false);
    assert!(conv.artifacts_panel);
    assert!(conv.connection_chrome);
    assert!(!conv.chats_changed);
    assert!(!conv.rooms_changed);
    assert!(!conv.archived_changed);
    assert!(!conv.switcher);
    assert!(!conv.look_prefs);

    // Searching messages + Conversation triggers switcher refresh.
    let conv_search = RefreshPlan::classify(&[Change::Conversation("other".into())], "active-chat", true);
    assert!(conv_search.switcher);
    assert!(!conv_search.connection_chrome);
}

#[test]
fn refresh_plan_skips_redundant_rooms_and_archived_rebuilds_on_normal_chat_selection() {
    let changes = [Change::Selection];
    let plan = RefreshPlan::classify(&changes, "chat-b", false);

    // Switching from chat-a to chat-b (neither is a room or archived): skip both!
    assert!(!plan.needs_rooms_rebuild(&changes, "chat-b", false, false));
    assert!(!plan.needs_archived_rebuild(&changes, false, false));

    // Selecting a pair room or leaving a selected room DOES rebuild rooms.
    assert!(plan.needs_rooms_rebuild(&changes, "pair:a:b", false, false));
    assert!(plan.needs_rooms_rebuild(&changes, "chat-b", true, false));
    assert!(plan.needs_rooms_rebuild(&changes, "room-1", false, true));

    // Selecting an archived chat or leaving an archived chat DOES rebuild archived.
    assert!(plan.needs_archived_rebuild(&changes, false, true));
    assert!(plan.needs_archived_rebuild(&changes, true, false));

    // Explicit Change::Rooms or Change::Archive always rebuilds.
    let arch_changes = [Change::Archive];
    let arch_plan = RefreshPlan::classify(&arch_changes, "chat-b", false);
    assert!(arch_plan.needs_archived_rebuild(&arch_changes, false, false));
}

#[test]
fn refresh_compact_width_saved_hosts_and_ancestor_chains() {
    // O(1)-space compact width calculation with empty list, queue badge, and clamping.
    let empty_w = compute_compact_width(std::iter::empty::<(&str, i32)>(), 14.0, 28.0);
    assert!((120.0..=320.0).contains(&empty_w));
    let no_q = compute_compact_width([("Alice", 0), ("Bob", 0)], 14.0, 28.0);
    let with_q = compute_compact_width([("Alice", 1), ("Bob", 0)], 14.0, 28.0);
    assert!((with_q - no_q - 22.0).abs() < 1e-4);

    assert_eq!(change_names(&[Change::Roster, Change::Live("s1".into())]), "Roster, Live");

    struct FakeSavedHosts {
        base: String,
        hosts: Vec<SavedHost>,
    }
    impl SavedHostsPort for FakeSavedHosts {
        fn base_url(&self) -> &str {
            &self.base
        }
        fn saved_hosts(&self) -> Vec<SavedHost> {
            self.hosts.clone()
        }
    }
    let hosts: Vec<SavedHost> = (1..=8)
        .map(|i| SavedHost {
            url: format!("https://host-{i}.example.com"),
            name: format!("Host {i}"),
            server_id: String::new(),
        })
        .collect();
    let port = FakeSavedHosts {
        base: "https://host-8.example.com".into(),
        hosts,
    };
    let shown = project_saved_hosts(&port);
    assert_eq!(shown.len(), 6);
    assert!(shown.iter().any(|h| h.url == "https://host-8.example.com" && h.current));
    assert_eq!(shown[0].name, "Host 1", "original relative order preserved");
    assert_eq!(shown[5].name, "Host 8");

    // Ancestor chains with multi-level helper hierarchy and cycle safety.
    let rows = vec![
        AgentRow { session: "root".into(), agent_id: "a-root".into(), ..Default::default() },
        AgentRow {
            session: "h1".into(),
            agent_id: "a-h1".into(),
            parent_agent_id: "a-root".into(),
            agent_role: "helper".into(),
            helper_chat: true,
            ..Default::default()
        },
        AgentRow {
            session: "h2".into(),
            agent_id: "a-h2".into(),
            parent_agent_id: "a-h1".into(),
            agent_role: "helper".into(),
            helper_chat: true,
            ..Default::default()
        },
        AgentRow {
            session: "cyc1".into(),
            agent_id: "a-c1".into(),
            parent_agent_id: "a-c2".into(),
            agent_role: "helper".into(),
            helper_chat: true,
            ..Default::default()
        },
        AgentRow {
            session: "cyc2".into(),
            agent_id: "a-c2".into(),
            parent_agent_id: "a-c1".into(),
            agent_role: "helper".into(),
            helper_chat: true,
            ..Default::default()
        },
    ];
    let by_id: HashMap<&str, &AgentRow> = rows.iter().map(|r| (r.agent_id.as_str(), r)).collect();
    let chains = compute_ancestor_chains(&rows, &by_id);
    assert_eq!(chains.get("root"), None);
    assert_eq!(chains.get("h1").map(Vec::as_slice), Some(&["root"][..]));
    assert_eq!(chains.get("h2").map(Vec::as_slice), Some(&["h1", "root"][..]));
    assert!(chains.get("cyc1").is_some_and(|c| c.len() <= 2));
}
