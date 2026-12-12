use super::search::near;
use super::*;

fn ranked(query: &str) -> Vec<&'static str> {
    let mut hits: Vec<(u32, usize, &str)> =
        entries().iter().enumerate().filter_map(|(i, e)| score(query, e.label, e.aliases, e.description).map(|s| (s, i, e.id))).collect();
    hits.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    hits.into_iter().map(|(_, _, id)| id).collect()
}

fn top3(query: &str, id: &str) {
    let hits = ranked(query);
    assert!(hits.iter().take(3).any(|h| *h == id), "{query:?} must find {id} in the top three: {hits:?}");
}

#[test]
fn every_command_and_setting_has_a_description_and_two_aliases() {
    let all = entries();
    for entry in &all {
        assert!(!entry.label.is_empty(), "{} has no label", entry.id);
        assert!(entry.description.len() > 10 && !entry.description.contains('\n'), "{} needs a one-line description", entry.id);
        assert!(entry.aliases.len() >= 2, "{} needs at least two aliases", entry.id);
        assert_eq!(all.iter().filter(|other| other.id == entry.id).count(), 1, "{} is registered twice", entry.id);
    }
}

#[test]
fn every_setting_has_a_section_and_a_toggle_defaults_on_or_off() {
    let sections = sections();
    for setting in settings().iter() {
        assert!(sections.contains(&setting.section), "{} has no section", setting.id());
        if let (Some(default), Control::Toggle { .. }) = (&setting.default, &setting.control) {
            assert!(default == "on" || default == "off", "{}: a toggle's default is on or off", setting.id());
        }
    }
    for id in ["nav-rail", "font-size", "reading-theme", "connection"] {
        assert!(setting(id).is_some(), "{id} is registered");
    }
}

#[test]
fn inherited_rows_reset_by_removing_overrides_before_the_theme_changes() {
    for id in [
        "reading-theme", "nav-rail", "shortcut-bar", "font-size", "radius", "headingscale",
        "scrollbarwidth", "messagespacing", "color.text", "interaction-mode",
    ] {
        let row = setting(id).unwrap();
        assert!(row.reset_to.is_some(), "{id} needs a reset callback");
        assert!(row.default.is_none(), "{id} cannot reset to a fixed value");
    }
    let all = settings();
    let appearance = reset_order(&all, "APPEARANCE");
    assert!(appearance.iter().any(|row| row.id() == "font-size"));
    assert_eq!(appearance.last().unwrap().id(), "reading-theme");
}

fn numeric_choices(settings: &Settings, id: &str) -> Vec<Choice> {
    let row = setting(id).unwrap();
    let Control::Number { min, max, step, unit, .. } = &row.control else {
        panic!("{id} must be a number");
    };
    let spec = crate::look::pref_of(id).unwrap();
    let now = core_prefs::number_of(settings, spec.name);
    row.number_options(settings, (*min, *max), *step, unit, now)
}

#[test]
fn picker_marks_the_live_default_even_when_current_and_default_are_between_steps() {
    let mut settings = Settings::in_memory();
    let marked = |settings: &Settings, id: &str, expected: &str| {
        let choices = numeric_choices(settings, id);
        let defaults: Vec<_> = choices.iter()
            .filter(|c| !c.description.is_empty())
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(defaults, [expected], "{id}");
    };
    marked(&settings, "messagespacing", "12");
    marked(&settings, "ui-scale", "1.15");
    core_prefs::set_text(&mut settings, "interactionmode", "keyboard").unwrap();
    marked(&settings, "messagespacing", "6");
    core_prefs::set_text(&mut settings, "messagespacing", "14").unwrap();
    marked(&settings, "messagespacing", "6");
    core_prefs::set_text(&mut settings, "readingtheme", "swiss-editorial").unwrap();
    marked(&settings, "messagespacing", "12");
    marked(&settings, "font-size", "16");
    marked(&settings, "radius", "0");
    marked(&settings, "scrollbarwidth", "4");
    marked(&settings, "headingscale", "178");
    core_prefs::set_text(&mut settings, "headingscale", "173").unwrap();
    marked(&settings, "headingscale", "178");
    let options = numeric_choices(&settings, "headingscale");
    let values: Vec<_> = options.iter().map(|c| c.value.as_str()).collect();
    assert!(values.windows(4).any(|w| w == ["170", "173", "178", "180"]));
    core_prefs::set_text(&mut settings, "readingtheme", "studio-dark").unwrap();
    marked(&settings, "headingscale", "144");
    marked(&settings, "radius", "10");
}

#[test]
fn peters_words_find_the_activity_bar() {
    for query in ["hide", "collapse", "toggle", "left bar", "icons", "rail", "activity", "colapse", "hdie", "navigation rail"] {
        top3(query, "nav-rail");
    }
}

#[test]
fn the_label_beats_an_alias_and_an_alias_beats_the_description() {
    assert_eq!(ranked("split")[..2], ["split-right", "split-down"]);
    assert_eq!(ranked("theme")[0], "reading-theme");
    assert_eq!(ranked("theme studio")[0], "theme-studio");
    assert_eq!(setting("theme-studio").unwrap().kind(), "action");
    assert_eq!(ranked("colour")[0], "reading-theme", "British spelling");
    assert_eq!(ranked("color")[0], "reading-theme", "American spelling");
    assert_eq!(ranked("mute")[0], "spoken-replies");
    top3("sidebar", "explorer");
    // The NOTIFICATIONS section answers "notifications"; its switch for
    // the phone by its own words.
    top3("notifications", "desktop-notifications");
    top3("pause phone", "pause-mobile-push");
    top3("double tap", "double-press");
    // Zoom is the chat's; the window's own size is its scale.
    assert_eq!(ranked("zoom in")[0], "chat-zoom-in");
    assert_eq!(ranked("zoom out")[0], "chat-zoom-out");
    assert_eq!(ranked("reset zoom")[0], "chat-zoom-reset");
    top3("magnify", "chat-zoom-in");
    top3("interface scale", "ui-scale");
    assert_eq!(ranked("avatar")[0], "avatar-size");
    assert_eq!(ranked("font size")[0], "font-size");
    assert_eq!(ranked("text size")[0], "font-size");
    top3("bigger text", "font-size");
    top3("portrait size", "avatar-size");
}

#[test]
fn a_number_steps_from_where_it_is_and_stays_in_range() {
    assert_eq!(stepped(15.0, 1, 11.0, 28.0, 1.0), 16.0, "from the theme's 15, + is 16, not the first step");
    assert_eq!(stepped(15.0, -1, 11.0, 28.0, 1.0), 14.0);
    assert_eq!(stepped(28.0, 1, 11.0, 28.0, 1.0), 28.0, "clamped at the top");
    assert_eq!(stepped(11.0, -3, 11.0, 28.0, 1.0), 11.0, "and the bottom");
    assert_eq!(stepped(1.15, 1, 1.0, 1.4, 0.05), 1.2, "no float noise");
    assert_eq!(stepped(1.1, 2, 1.0, 1.4, 0.1), 1.3);
    assert_eq!(number_text(1.2000000001, 0.05), "1.20");
    assert_eq!(number_text(16.0, 1.0), "16");
    assert_eq!(number_text(12.5, 1.0), "12.5", "an off-step value keeps its own decimals");
    assert_eq!(stepped(12.5, 1, 11.0, 28.0, 1.0), 13.5);
    assert_eq!(steps(1.0, 1.2, 0.1, 1.0), [1.0, 1.1, 1.2]);
    assert_eq!(steps(11.0, 13.0, 1.0, 12.5), [11.0, 12.0, 12.5, 13.0], "an off-step value is listed where it falls");
    assert_eq!(with_unit("16", "px"), "16 px");
    assert_eq!(with_unit("115", "%"), "115%");
}

#[test]
fn every_word_must_match() {
    assert_eq!(ranked("split right"), ["split-right"]);
    assert!(ranked("split banana").is_empty());
    assert!(score("", "Anything", &[], "").is_some());
}

#[test]
fn typos_are_forgiven_only_so_far() {
    assert!(near("colapse", "collapse"));
    assert!(near("hdie", "hide"));
    assert!(near("timstamps", "timestamps"));
    assert!(!near("hid", "hide"), "three letters are matched exactly");
    assert!(!near("zebra", "theme"));
    assert!(!near("hide", "identity"), "a shorter start is not a typo");
}

#[test]
fn duplicate_vim_setting_is_removed_and_theme_colors_are_collapsed_by_default() {
    use clarp_presenter::settings_layout::{DISCLOSURE_THEME_COLORS, SettingPlacement, placement_for};

    // DESK-068: no duplicate `vim` setting row in the Settings catalogue.
    assert!(setting("vim").is_none(), "duplicate Vim mode row must not be registered");
    assert!(setting("interaction-mode").is_some(), "single Keyboard Focus Mode (Vim) control stays");
    top3("vim mode", "interaction-mode");

    // DESK-055: all 20 color.* overrides remain registered for search/expansion and collapse behind theme-colors.
    let color_settings: Vec<&str> = settings()
        .iter()
        .filter(|s| s.id().starts_with("color."))
        .map(Setting::id)
        .collect();
    assert_eq!(color_settings.len(), 20);
    for id in color_settings {
        assert_eq!(placement_for(id, "COLOURS"), SettingPlacement::Collapsed(DISCLOSURE_THEME_COLORS));
    }

    // Disclosures start collapsed and toggle cleanly.
    crate::settings_view::collapse_all_disclosures();
    assert!(!crate::settings_view::is_disclosure_expanded(DISCLOSURE_THEME_COLORS));
    assert!(crate::settings_view::toggle_disclosure(DISCLOSURE_THEME_COLORS));
    assert!(crate::settings_view::is_disclosure_expanded(DISCLOSURE_THEME_COLORS));
    crate::settings_view::collapse_all_disclosures();
    assert!(!crate::settings_view::is_disclosure_expanded(DISCLOSURE_THEME_COLORS));
}

#[test]
fn registered_settings_split_cleanly_between_client_and_host_and_cross_scope_search_finds_both() {
    use clarp_presenter::settings_layout::{SettingScope, scope_for};

    clarp_core::i18n::set_current("en");

    // Verify client-local vs host-backed catalogue placement on real registered settings.
    for id in [
        "timestamps",
        "reading-theme",
        "theme-studio",
        "font",
        "font-size",
        "language",
        "spoken-replies",
        "desktop-notifications",
        "notification-sound",
        "pause-mobile-push",
        "interaction-mode",
        "shared-filesystem",
        "credentialsbackend",
        "scroll-dashcam",
        "pref-edit-file",
    ] {
        let s = setting(id).unwrap_or_else(|| panic!("{id} must be registered"));
        assert_eq!(scope_for(s.id(), s.section), SettingScope::Client, "{id} must be Client");
    }
    assert_eq!(setting("shared-filesystem").unwrap().section, "ALL SETTINGS");
    assert_eq!(setting("credentialsbackend").unwrap().section, "ALL SETTINGS");

    for id in [
        "send-while-working",
        "agent-messages",
        "tool-explanations",
        "voice-provider",
        "voice-fallback",
        "transcription-engine",
        "live-transcription",
        "notify-reply",
        "connection",
        "orchestrator",
        "kept-most",
    ] {
        let s = setting(id).unwrap_or_else(|| panic!("{id} must be registered"));
        assert_eq!(scope_for(s.id(), s.section), SettingScope::Host, "{id} must be Host");
    }

    // Build synthetic SettingRows spanning both scopes and verify unified search finds both
    // and preserves each row's scope badge.
    let all_rows: Vec<crate::SettingRow> = settings()
        .iter()
        .map(|s| {
            let scope = scope_for(s.id(), s.section);
            crate::SettingRow {
                kind: s.kind().into(),
                id: s.id().into(),
                label: s.entry.label_text().into(),
                description: s.entry.description_text().into(),
                scope: scope.wire().into(),
                scope_label: scope.badge_label().into(),
                ..crate::SettingRow::default()
            }
        })
        .collect();

    let gemini_hits = crate::settings_view::filter(all_rows.clone(), "gemini");
    assert!(
        gemini_hits
            .iter()
            .any(|r| r.id == "transcription-engine" && r.scope == "host" && r.scope_label == "Host"),
        "searching 'gemini' must surface Host transcription-engine with Host badge"
    );

    let theme_hits = crate::settings_view::filter(all_rows.clone(), "theme");
    assert!(
        theme_hits
            .iter()
            .any(|r| r.id == "reading-theme" && r.scope == "client" && r.scope_label == "Client"),
        "searching 'theme' must surface Client reading-theme with Client badge"
    );

    let voice_hits = crate::settings_view::filter(all_rows, "voice");
    assert!(
        voice_hits.iter().any(|r| r.id == "spoken-replies" && r.scope == "client"),
        "searching 'voice' must find Client spoken-replies"
    );
    assert!(
        voice_hits.iter().any(|r| r.id == "voice-provider" && r.scope == "host"),
        "searching 'voice' must find Host voice-provider"
    );
}
