use serde_json::json;
use super::editing::add_unchecked;
use super::*;

fn all() -> Facts {
    Facts { attention: true, agent: true, rows: true, can_send: true, busy: true, playing: true, behind: true, folds: true, artifacts: true, artifact: true, layout_warning: true, work: true, queued: true }
}

#[test]
fn child_states_inherit_and_override_by_action() {
    let none = Overrides::new();
    // Escape in a pane is navigation's "Chat", not workspace's "Navigate".
    let pane = resolve("pane", &none, Some(all()));
    assert_eq!(pane.iter().find(|b| b.action == "escape").unwrap().label, "Chat");
    assert_eq!(pane.iter().find(|b| b.action == "split-right").unwrap().keys, ["Alt+V", "Ctrl+Alt+V", "Ctrl+Shift+V"]);
    assert!(pane.iter().any(|b| b.action == "settings"), "main's bindings reach a pane");
    assert_eq!(action_for("pane", "E", &none, all()), Some("focus-sidebar"));
    // Ctrl+= / Ctrl+- / Ctrl+0 zoom the chat, from the chat and the
    // composer alike; the window's scale is Ctrl+Alt+PageUp/PageDown/0.
    for state in ["pane", "composer", "sidebar"] {
        assert_eq!(action_for(state, "Ctrl+=", &none, all()), Some("chat-zoom-in"), "{state}");
        assert_eq!(action_for(state, "Ctrl++", &none, all()), Some("chat-zoom-in"), "{state}: = needs Shift on some layouts");
        assert_eq!(action_for(state, "Ctrl+-", &none, all()), Some("chat-zoom-out"), "{state}");
        assert_eq!(action_for(state, "Ctrl+0", &none, all()), Some("chat-zoom-reset"), "{state}");
        assert_eq!(action_for(state, "Ctrl+Alt+PageUp", &none, all()), Some("ui-larger"), "{state}");
        assert_eq!(action_for(state, "Ctrl+Alt+PageDown", &none, all()), Some("ui-smaller"), "{state}");
        assert_eq!(action_for(state, "Ctrl+Alt+0", &none, all()), Some("ui-reset"), "{state}");
    }
    assert_eq!(action_for("sidebar", "Left", &none, all()), Some("fold"));
    assert_eq!(action_for("sidebar", "H", &none, all()), Some("focus-pane"), "H is the chat everywhere");
    assert_eq!(action_for("sidebar", "P", &none, all()), Some("toggle-preview"));
    assert_eq!(action_for("composer", "Ctrl+E", &none, all()), Some("focus-sidebar"));
    assert_eq!(action_for("composer", "Ctrl+H", &none, all()), Some("focus-pane"));
    assert_eq!(action_for("pane", "Ctrl+E", &none, all()), Some("focus-sidebar"));
    assert_eq!(action_for("sidebar", "Right", &none, all()), Some("unfold"));
    assert_eq!(action_for("composer", "E", &none, all()), None, "letters type in the composer");
    assert_eq!(action_for("composer", "Return", &none, all()), None, "the composer sends by itself");
    assert_eq!(action_for("composer", "Ctrl+Alt+V", &none, all()), Some("split-right"));
    assert!(resolve("blocked", &none, Some(all())).is_empty());
    assert_eq!(action_for("pane", "F", &none, all()), Some("link-hints"));
    assert_eq!(action_for("composer", "Ctrl+L", &none, all()), Some("link-hints"), "the chord works while typing");
    assert_eq!(action_for("composer", "F", &none, all()), None, "F types in the composer");
    assert_eq!(action_for("hints", "7", &none, all()), Some("hint-digit"));
    assert_eq!(action_for("hints", "Escape", &none, all()), Some("hint-cancel"));
    assert_eq!(action_for("hints", "Ctrl+K", &none, all()), None, "hints own the keyboard");
}

#[test]
fn processes_open_from_the_chat_the_composer_the_explorer_and_updates() {
    let none = Overrides::new();
    for state in ["pane", "composer", "sidebar", "search"] {
        assert_eq!(action_for(state, "Ctrl+Shift+P", &none, all()), Some("agent-processes"), "{state}");
    }
    assert_eq!(action_for("sidebar", "Shift+P", &none, all()), Some("agent-processes"), "the explorer row's own key");
    assert_eq!(action_for("sidebar", "P", &none, all()), Some("toggle-preview"), "P stays the preview");
    assert_eq!(action_for("composer", "Shift+P", &none, all()), None, "P types in the composer");
    assert_eq!(action_for("updates", "Ctrl+Shift+P", &none, Facts::default()), Some("agent-processes"), "Updates lists every job");
    assert_eq!(action_for("pane", "Ctrl+Shift+P", &none, Facts::default()), None, "no agent, nothing to list");
    // The bar offers it while something runs; the key works regardless.
    let idle = Facts { agent: true, ..Facts::default() };
    assert_eq!(action_for("composer", "Ctrl+Shift+P", &none, idle), Some("agent-processes"));
    assert!(!hints("composer", &none, idle).iter().any(|b| b.action == "agent-processes"));
    assert!(hints("composer", &none, Facts { work: true, ..idle }).iter().any(|b| b.action == "agent-processes"));
    assert!(hints("updates", &none, Facts::default()).iter().any(|b| b.action == "agent-processes" && b.label == "Jobs"));
    // Customisable like the rest: a key of one's own in the chats.
    assert!(actions().iter().any(|(a, l)| *a == "agent-processes" && *l == "Processes"));
    let mut mine = Overrides::new();
    mine.entry("agent-processes".into()).or_default().insert("workspace".into(), Change { add: vec!["Ctrl+Alt+J".into()], remove: vec!["Ctrl+Shift+P".into()] });
    assert_eq!(action_for("composer", "Ctrl+Alt+J", &mine, all()), Some("agent-processes"));
    assert_eq!(action_for("composer", "Ctrl+Shift+P", &mine, all()), None, "the default key is taken off");
    // No other binding answers to it anywhere.
    for state in STATES {
        for binding in resolve(state, &none, Some(all())) {
            if binding.action != "agent-processes" {
                assert!(!binding.keys.iter().any(|k| k == "Ctrl+Shift+P"), "{state}: {} also has Ctrl+Shift+P", binding.action);
            }
        }
    }
}

#[test]
fn guards_hide_bindings_that_cannot_run() {
    let none = Overrides::new();
    let nothing = Facts::default();
    assert_eq!(action_for("pane", "N", &none, nothing), None);
    assert_eq!(action_for("pane", "N", &none, Facts { attention: true, ..nothing }), Some("next-attention"));
    assert_eq!(action_for("pane", "Ctrl+End", &none, nothing), None);
    assert!(!hints("composer", &none, nothing).iter().any(|b| b.action == "queue"));
    assert!(hints("composer", &none, all()).iter().any(|b| b.action == "queue"));
}

/// With the live status line hidden, the bar names the stop key while
/// the agent works, wherever the keyboard is; idle, the key still works
/// but the bar does not offer it.
#[test]
fn the_bar_names_stop_while_the_agent_works() {
    let none = Overrides::new();
    let idle = Facts { agent: true, ..Facts::default() };
    let busy = Facts { busy: true, ..idle };
    for state in ["pane", "composer", "sidebar"] {
        let stop = hints(state, &none, busy).into_iter().find(|b| b.action == "stop-agent");
        assert!(stop.as_ref().is_some_and(|b| b.keys.first().map(String::as_str) == Some("Ctrl+.") && b.label == "Stop"), "{state}: {stop:?}");
        assert!(!hints(state, &none, idle).iter().any(|b| b.action == "stop-agent"), "{state}: not while idle");
    }
    assert_eq!(action_for("pane", "Ctrl+.", &none, idle), Some("stop-agent"), "the key works idle as before");
}

fn custom_profile() -> Overrides {
    // Ctrl+J is next attention's: taking it over leaves N for that.
    let clash = add(&Overrides::new(), "next-agent", "main", "Ctrl+J").unwrap_err();
    let Refusal::Clash(found) = clash.clone() else { panic!("Ctrl+J is next attention's: {clash:?}") };
    assert!(found.iter().any(|c| c.actions.contains(&"next-attention") && c.state == "main"), "{found:?}");
    let taken = take_over(&Overrides::new(), "next-agent", "main", "Ctrl+J").unwrap();
    add(&taken, "next-agent", "main", "Right Right").unwrap()
}

#[test]
fn keys_parse_and_spell_doubles() {
    assert_eq!(parse_key("ctrl+j").as_deref(), Ok("Ctrl+J"));
    assert_eq!(parse_key("Shift+Ctrl+alt+v").as_deref(), Ok("Ctrl+Alt+Shift+V"), "modifiers in the map's order");
    assert_eq!(parse_key("Right Right").as_deref(), Ok("Right Right"));
    assert_eq!(parse_key(" right   right ").as_deref(), Ok("Right Right"));
    assert_eq!(parse_key("Enter").as_deref(), Ok("Return"));
    assert_eq!(parse_key("Ctrl+=").as_deref(), Ok("Ctrl+="));
    assert_eq!(parse_key("F7").as_deref(), Ok("F7"));
    assert!(parse_key("Right Left").is_err(), "a double press is one key twice");
    assert!(parse_key("J J J").is_err());
    assert!(parse_key("Ctrl+").is_err());
    assert!(parse_key("Ctrl+Banana").is_err());
    assert!(parse_key("").is_err());
    assert_eq!(display("Right Right"), "Right ×2");
    assert_eq!(display("Ctrl+Return"), if cfg!(target_os = "macos") { "Cmd+Enter" } else { "Ctrl+Enter" });
    assert_eq!(display("Escape"), "Esc");
}

#[test]
fn several_bindings_per_action_save_and_load() {
    let overrides = custom_profile();
    assert_eq!(keys_in("pane", "next-agent", &overrides), ["Ctrl+J", "Right Right"]);
    assert_eq!(from_settings(&to_settings(&overrides)), overrides, "kept in settings as is");
    assert_eq!(import(&export(&overrides)).unwrap(), overrides, "and in an exported profile");
    assert!(export(&overrides).contains("\"version\": 2"));
    // A one-chord profile from before still loads: its key replaces the default.
    let old = import(r#"{"version": 1, "bindings": {"switcher": "Ctrl+P"}}"#).unwrap();
    assert_eq!(action_for("pane", "Ctrl+P", &old, all()), Some("switcher"));
    assert_eq!(action_for("pane", "Ctrl+K", &old, all()), None, "the default key is replaced");
    assert_eq!(action_for("launch", "Ctrl+P", &old, all()), Some("switcher"));
    assert_eq!(from_settings(&json!({"switcher": "Ctrl+P"})), old, "the old setting too");
    assert!(import(r#"{"version": 3, "bindings": {}}"#).is_err());
    assert!(import(r#"{"version": 2, "bindings": {"no-such-action": {"main": {"add": ["Ctrl+Q"]}}}}"#).is_err());
    assert!(import(r#"{"version": 2, "bindings": {"mute": {"nowhere": {"add": ["Ctrl+Q"]}}}}"#).is_err());
    assert!(import(r#"{"version": 2, "bindings": {"mute": {"main": {"add": ["Right Left"]}}}}"#).is_err());
}

#[test]
fn user_bindings_reach_child_contexts_and_add_to_defaults() {
    let overrides = custom_profile();
    for state in ["main", "workspace", "navigation", "pane", "sidebar", "settings", "updates", "composer"] {
        assert_eq!(action_for(state, "Ctrl+J", &overrides, all()), Some("next-agent"), "Ctrl+J in {state}");
    }
    assert_eq!(action_for("pane", "N", &overrides, all()), Some("next-attention"), "N is still next attention");
    assert_eq!(action_for("launch", "Ctrl+J", &overrides, all()), None, "dialogs are not everywhere");
    // A binding in the explorer is the explorer's alone.
    let explorer = add(&Overrides::new(), "mute", "sidebar", "Shift+M").unwrap();
    assert_eq!(action_for("sidebar", "Shift+M", &explorer, all()), Some("mute"));
    assert_eq!(action_for("pane", "Shift+M", &explorer, all()), None);
    // Any action, not only a few; removing a default and resetting it.
    let gone = remove(&Overrides::new(), "next-attention", "navigation", "N");
    assert_eq!(action_for("sidebar", "N", &gone, all()), None);
    assert_eq!(action_for("sidebar", "Ctrl+J", &gone, all()), Some("next-attention"));
    assert!(reset(&gone, "next-attention", "navigation").is_empty());
    let both = remove(&custom_profile(), "next-agent", "main", "Ctrl+J");
    assert_eq!(keys_in("pane", "next-agent", &both), ["Right Right"]);
    // The user's own keys come first, for the bar.
    let extra = add(&Overrides::new(), "switcher", "main", "Ctrl+P").unwrap();
    assert_eq!(keys_in("pane", "switcher", &extra), ["Ctrl+P", "Space", "Ctrl+K"]);
    assert_eq!(hints("pane", &extra, all()).iter().find(|b| b.action == "switcher").unwrap().keys[0], "Ctrl+P");
}

#[test]
fn typing_keys_from_outside_never_reach_the_composer() {
    let overrides = custom_profile();
    assert!(!keys_in("composer", "next-agent", &overrides).contains(&"Right Right".to_owned()));
    assert_eq!(double_action("composer", "Right", &overrides, all()), None, "Right Right moves the cursor twice");
    let letters = add(&Overrides::new(), "mute", "main", "M").unwrap();
    assert_eq!(action_for("pane", "M", &letters, all()), Some("mute"));
    assert_eq!(action_for("composer", "M", &letters, all()), None, "M types");
    assert_eq!(action_for("search", "M", &letters, all()), None);
    // Bound there on purpose, it works there.
    let there = add(&overrides, "next-agent", "composer", "Right Right").unwrap();
    assert_eq!(double_action("composer", "Right", &there, all()), Some("next-agent"));
}

#[test]
fn clashes_are_found_refused_and_taken_over() {
    let clash = add(&Overrides::new(), "next-agent", "main", "J").unwrap_err();
    let Refusal::Clash(found) = clash.clone() else { panic!("{clash:?}") };
    let states: Vec<&str> = found.iter().map(|c| c.state).collect();
    assert!(states.contains(&"sidebar") && states.contains(&"pane"), "J is the explorer's next and the chat's next card: {states:?}");
    let taken = take_over(&Overrides::new(), "next-agent", "main", "J").unwrap();
    assert!(clashes(&taken).is_empty());
    assert_eq!(action_for("sidebar", "J", &taken, all()), Some("next-agent"));
    assert_eq!(action_for("sidebar", "Down", &taken, all()), Some("agent-next"), "the other keys stay");
    assert!(matches!(add(&Overrides::new(), "zoom", "main", "Ctrl+V"), Err(Refusal::Reserved(_))));
    assert!(matches!(add(&Overrides::new(), "zoom", "main", "Ctrl+C Ctrl+C"), Err(Refusal::Reserved(_))));
    assert!(take_over(&Overrides::new(), "zoom", "main", "Ctrl+Z").is_err(), "reserved cannot be taken over");
    assert!(matches!(add(&Overrides::new(), "zoom", "main", "Banana"), Err(Refusal::Invalid(_))));
    // A double press is not its single press.
    assert!(add(&Overrides::new(), "next-agent", "sidebar", "Right Right").is_ok());
    assert!(clashes(&Overrides::new()).is_empty(), "the defaults agree");
    let clash = add(&custom_profile(), "mute", "pane", "Right Right").unwrap_err();
    assert!(matches!(clash, Refusal::Clash(_)), "inherited from everywhere: {clash:?}");
    assert!(import(&export(&add_unchecked(&custom_profile(), "mute", "pane", "Right Right"))).unwrap_err().contains("Right ×2"), "a clashing profile is refused");
}

#[test]
fn a_double_press_is_its_second_press_within_the_window() {
    let window = std::time::Duration::from_millis(300);
    let t0 = std::time::Instant::now();
    let ms = |n| t0 + std::time::Duration::from_millis(n);
    let mut presses = Presses::default();
    assert!(!presses.press("Right", t0, window, false));
    assert!(presses.press("Right", ms(200), window, false), "the second in time");
    assert!(!presses.press("Right", ms(300), window, false), "a third starts again");
    assert!(!presses.press("Right", ms(700), window, false), "too late");
    assert!(!presses.press("Left", ms(750), window, false));
    assert!(!presses.press("Right", ms(800), window, false), "another key between");
    assert!(!presses.press("Right", ms(820), window, true), "a held key repeating is not a double press");
    assert!(!presses.press("Right", ms(900), window, false));
    assert!(presses.press("Right", ms(1199), window, false));
}

#[test]
fn a_single_press_keeps_its_meaning() {
    let overrides = custom_profile();
    let nothing = Facts { rows: true, ..Facts::default() };
    // Nothing is on Right in the chat: the second Right is the next agent.
    assert_eq!(action_for("pane", "Right", &overrides, nothing), None);
    assert_eq!(double_action("pane", "Right", &overrides, nothing), Some("next-agent"));
    // On a gallery or a clip Right steps or seeks, each press, at once.
    let card = Facts { artifact: true, artifacts: true, ..nothing };
    assert_eq!(action_for("pane", "Right", &overrides, card), Some("artifact-forward"));
    assert_eq!(double_action("pane", "Right", &overrides, card), None, "seeking twice is not a jump");
    // The explorer's Right unfolds; with nothing to unfold it is free.
    assert_eq!(double_action("sidebar", "Right", &overrides, Facts { folds: true, ..nothing }), None);
    assert_eq!(double_action("sidebar", "Right", &overrides, nothing), Some("next-agent"));
    // Bound in the explorer itself, the first Right unfolds and the second jumps.
    let there = add(&overrides, "next-agent", "sidebar", "Right Right").unwrap();
    assert_eq!(action_for("sidebar", "Right", &there, Facts { folds: true, ..nothing }), Some("unfold"));
    assert_eq!(double_action("sidebar", "Right", &there, Facts { folds: true, ..nothing }), Some("next-agent"));
    assert_eq!(double_action("pane", "Left", &overrides, nothing), None);
}

#[test]
fn every_action_can_be_bound_but_not_a_control_s_own_keys() {
    let actions: Vec<&str> = actions().iter().map(|(a, _)| *a).collect();
    for action in ["next-agent", "previous-agent", "mute", "next-attention", "agent-next", "orchestrator", "escape"] {
        assert!(actions.contains(&action), "{action}");
    }
    for action in ["send", "newline", "hint-digit", "artifact-choose", "launch-model"] {
        assert!(!actions.contains(&action), "{action} is the control's");
    }
    assert!(matches!(add(&Overrides::new(), "send", "composer", "Ctrl+Q"), Err(Refusal::Invalid(_))));
}

#[test]
fn tabs_have_ctrl_keys_and_the_hub_keeps_ctrl_t() {
    let none = Overrides::new();
    for state in ["pane", "sidebar", "composer", "settings"] {
        assert_eq!(action_for(state, "Ctrl+T", &none, all()), Some("new-workspace"), "Ctrl+T in {state}");
        assert_eq!(action_for(state, "Ctrl+Tab", &none, all()), Some("next-workspace"), "Ctrl+Tab in {state}");
        assert_eq!(action_for(state, "Ctrl+Shift+Tab", &none, all()), Some("previous-workspace"), "Ctrl+Shift+Tab in {state}");
    }
    assert_eq!(action_for("pane", "Ctrl+Alt+W", &none, all()), Some("next-workspace"), "the old key stays");
    // Ctrl+W closes a tab from the chat and the explorer, never while typing.
    assert_eq!(action_for("pane", "Ctrl+W", &none, all()), Some("close-workspace"));
    assert_eq!(action_for("sidebar", "Ctrl+W", &none, all()), Some("close-workspace"));
    assert_eq!(action_for("composer", "Ctrl+W", &none, all()), None);
    assert_eq!(action_for("pane", "Ctrl+Shift+W", &none, all()), Some("close-pane"), "Ctrl+Shift+W still closes a pane");
    // In the New Session hub Ctrl+T is still Show all.
    assert_eq!(keys_in("launch", "launch-show-all", &none), ["Ctrl+T"]);
    assert_eq!(action_for("launch", "Ctrl+T", &none, all()), None, "the hub handles it");
    // Capital J and K walk the cards too (vim mode's way onto them).
    assert_eq!(action_for("pane", "Shift+K", &none, all()), Some("artifact-previous"));
    assert_eq!(action_for("pane", "Shift+J", &none, all()), Some("artifact-next"));
    assert!(clashes(&none).is_empty(), "the defaults agree: {:?}", clashes(&none));
}

#[test]
fn question_mark_is_help_outside_text_fields() {
    let none = Overrides::new();
    for state in ["pane", "sidebar", "settings", "updates"] {
        assert_eq!(action_for(state, "?", &none, all()), Some("help-keys"), "? in {state}");
    }
    assert_eq!(action_for("composer", "?", &none, all()), None, "? types in the composer");
    assert_eq!(action_for("search", "?", &none, all()), None);
    assert_eq!(user_keys("pane", "next-agent", &custom_profile()), ["Ctrl+J", "Right Right"]);
    assert!(user_keys("pane", "switcher", &custom_profile()).is_empty(), "defaults are not the user's");
}

#[test]
fn the_user_s_own_keys_are_known_so_they_win_over_vim() {
    let mine = add(&Overrides::new(), "mute", "main", "M").unwrap();
    assert!(user_bound("pane", "M", &mine));
    assert!(user_bound("sidebar", "M", &mine));
    assert!(!user_bound("composer", "M", &mine), "a typing key bound further out never reaches the composer");
    assert!(!user_bound("pane", "J", &mine), "a default is not the user's");
    let removed = remove(&Overrides::new(), "next-attention", "navigation", "N");
    assert!(!user_bound("pane", "N", &removed), "taking a key away binds nothing");
}

#[test]
fn key_events_are_spelled_like_the_map() {
    assert_eq!(normalize_chord(KeyInput::Text("v"), true, true, false).as_deref(), Some("Ctrl+Alt+V"));
    assert_eq!(normalize_chord(KeyInput::Text("e"), false, false, false).as_deref(), Some("E"));
    assert_eq!(normalize_chord(KeyInput::Named(NamedKey::Escape), false, false, false).as_deref(), Some("Escape"));
    assert_eq!(normalize_chord(KeyInput::Named(NamedKey::Backtab), false, false, true).as_deref(), Some("Shift+Tab"));
    assert_eq!(normalize_chord(KeyInput::Named(NamedKey::Backtab), false, false, false).as_deref(), Some("Shift+Tab"));
    assert_eq!(normalize_chord(KeyInput::Named(NamedKey::Return), true, false, false).as_deref(), Some("Ctrl+Return"));
    assert_eq!(normalize_chord(KeyInput::Text(" "), false, false, false).as_deref(), Some("Space"));
    assert_eq!(normalize_chord(KeyInput::Text("="), true, false, true).as_deref(), Some("Ctrl+="), "a symbol keeps its own shift");
    assert_eq!(normalize_chord(KeyInput::Named(NamedKey::Modifier), true, false, false), None);
}

#[test]
fn v_in_the_chat_selects_text() {
    let none = Overrides::new();
    assert_eq!(action_for("pane", "V", &none, all()), Some("select-text"));
    assert_eq!(action_for("sidebar", "V", &none, all()), Some("toggle-compact"), "V in the explorer stays the compact view");
}

#[test]
fn w_shows_work_and_c_the_other_view_in_the_chat() {
    let none = Overrides::new();
    assert_eq!(action_for("pane", "W", &none, all()), Some("show-work"));
    assert_eq!(action_for("pane", "C", &none, all()), Some("chat-view"));
    assert_eq!(action_for("composer", "W", &none, all()), None, "never while typing");
    assert_eq!(action_for("sidebar", "C", &none, all()), None, "nor in the explorer");
}

#[test]
fn ctrl_f_finds_in_the_open_chat_and_ctrl_shift_f_in_every_chat() {
    let none = Overrides::new();
    for state in ["composer", "pane", "sidebar"] {
        assert_eq!(action_for(state, "Ctrl+F", &none, all()), Some("find-in-chat"), "{state}");
        assert_eq!(action_for(state, "Ctrl+Shift+F", &none, all()), Some("search-messages"), "{state}");
    }
    // Where no chat shows, the action itself searches every chat.
    assert_eq!(action_for("settings", "Ctrl+F", &none, all()), Some("find-in-chat"));
    assert!(clashes(&none).is_empty(), "{:?}", clashes(&none));
    assert_eq!(action_for("sidebar", "/", &none, all()), Some("agent-search"), "/ still filters the explorer");
}

#[test]
fn shift_f5_refreshes_the_agents_and_f5_the_chat() {
    let none = Overrides::new();
    assert_eq!(normalize_chord(KeyInput::Named(NamedKey::F5), false, false, true).as_deref(), Some("Shift+F5"));
    for state in ["pane", "sidebar"] {
        assert_eq!(action_for(state, "Shift+F5", &none, all()), Some("refresh-agents"), "{state}");
        assert_eq!(action_for(state, "F5", &none, all()), Some("refresh"), "{state}");
    }
}

#[test]
fn option_keeps_making_characters_while_typing() {
    // On a Mac Option+letter types a character (Option+E an accent):
    // nothing bound where text is typed may take Alt with one key alone.
    for typing in ["composer", "search", "settings-search"] {
        let mut name = Some(typing);
        while let Some(current) = name {
            for binding in state(current) {
                for key in &binding.keys {
                    let plain_alt = key.strip_prefix("Alt+").is_some_and(|rest| rest.chars().count() == 1);
                    assert!(!plain_alt, "{typing} reaches {current}'s {key} ({})", binding.action);
                }
            }
            name = parent(current);
        }
    }
}

/// Ctrl+I opens the agent profile wherever an agent is open, the
/// composer included; inside the profile digits, arrows, Tab and Enter
/// are its own, Escape closes it. A user who already had Ctrl+I keeps it.
#[test]
fn ctrl_i_opens_the_profile_and_the_profile_has_its_keys() {
    let none = Overrides::new();
    for state in ["pane", "composer", "sidebar", "search", "settings", "updates"] {
        assert_eq!(action_for(state, "Ctrl+I", &none, all()), Some("agent-profile"), "{state}");
    }
    assert_eq!(action_for("pane", "Ctrl+I", &none, Facts::default()), None, "no agent, no profile");
    assert!(hints("composer", &none, all()).iter().any(|b| b.action == "agent-profile" && b.keys[0] == "Ctrl+I"));
    for state in ["launch", "modal", "transit", "hints"] {
        assert_ne!(action_for(state, "Ctrl+I", &none, all()), Some("agent-profile"), "{state}: dialogs keep their keys");
    }
    assert_eq!(action_for("profile", "3", &none, all()), Some("profile-section"));
    assert_eq!(action_for("profile", "Down", &none, all()), Some("profile-down"));
    assert_eq!(action_for("profile", "K", &none, all()), Some("profile-up"));
    assert_eq!(action_for("profile", "Tab", &none, all()), Some("profile-next-card"));
    assert_eq!(action_for("profile", "Shift+Tab", &none, all()), Some("profile-previous-card"));
    assert_eq!(action_for("profile", "Return", &none, all()), Some("profile-enter"));
    assert_eq!(action_for("profile", "Escape", &none, all()), Some("escape"));
    assert_eq!(action_for("profile", "Ctrl+I", &none, all()), None, "the chats' keys stay out of the dialog");
    assert!(clashes(&none).is_empty(), "{:?}", clashes(&none));
    assert!(actions().iter().any(|(a, _)| *a == "profile-down") && !actions().iter().any(|(a, _)| *a == "profile-section"));
    // Bound to something else before Ctrl+I was the profile's: the
    // user's binding runs, from settings and from an exported profile.
    let mine = from_settings(&json!({"mute": {"main": {"add": ["Ctrl+I"]}}}));
    assert_eq!(action_for("composer", "Ctrl+I", &mine, all()), Some("mute"));
    assert!(!hints("pane", &mine, all()).iter().any(|b| b.action == "agent-profile"), "the bar does not offer a key that runs something else");
    assert!(yields("agent-profile", &mine) && shown("pane", "agent-profile", &mine).is_none());
    assert_eq!(import(&export(&mine)).unwrap(), mine);
    // And rebinding the profile works as for any action.
    let moved = take_over(&none, "agent-profile", "main", "Ctrl+Alt+P").unwrap();
    assert_eq!(action_for("pane", "Ctrl+Alt+P", &moved, all()), Some("agent-profile"));
    let gone = remove(&none, "agent-profile", "main", "Ctrl+I");
    assert_eq!(action_for("composer", "Ctrl+I", &gone, all()), None);
}

#[test]
fn normalize_chord_handles_control_chars_empty_and_multi_char_text() {
    assert_eq!(normalize_chord(KeyInput::Text(""), false, false, false), None);
    assert_eq!(normalize_chord(KeyInput::Text("\n"), false, false, false), None);
    assert_eq!(normalize_chord(KeyInput::Text("\u{0007}"), false, false, false), None);
    assert_eq!(normalize_chord(KeyInput::Text("ab"), false, false, false), None);
    assert_eq!(normalize_chord(KeyInput::Named(NamedKey::Space), true, false, true).as_deref(), Some("Ctrl+Shift+Space"));
    assert_eq!(normalize_chord(KeyInput::Named(NamedKey::F12), false, true, false).as_deref(), Some("Alt+F12"));
    assert_eq!(normalize_chord(KeyInput::Text("?"), false, false, true).as_deref(), Some("?"));
}

#[test]
fn double_press_window_clamps_bounds_and_defaults() {
    assert_eq!(double_press_window(None), std::time::Duration::from_millis(300));
    assert_eq!(double_press_window(Some(50)), std::time::Duration::from_millis(150));
    assert_eq!(double_press_window(Some(500)), std::time::Duration::from_millis(500));
    assert_eq!(double_press_window(Some(9000)), std::time::Duration::from_millis(1000));
}

#[test]
fn shown_or_fast_path_and_customised_flag() {
    let none = Overrides::new();
    assert_eq!(shown_or("pane", "mute", &none, "Ctrl+M"), "Ctrl+M");
    assert!(!customised(&none, "mute", "main"));
    let custom = add(&none, "mute", "main", "Ctrl+Alt+M").unwrap();
    assert!(customised(&custom, "mute", "main"));
    assert!(!customised(&custom, "mute", "pane"));
    assert_eq!(shown_or("pane", "mute", &custom, "Ctrl+M"), display("Ctrl+Alt+M"));
    let cleared = reset(&custom, "mute", "main");
    assert!(!customised(&cleared, "mute", "main"));
    assert!(cleared.is_empty());
}

#[test]
fn refusal_display_formats_invalid_reserved_and_clash() {
    let inv = Refusal::Invalid("bad key".into());
    assert_eq!(inv.to_string(), "bad key");
    let res = Refusal::Reserved("Ctrl+C".into());
    assert!(res.to_string().contains("reserved"), "{res}");
    let clash = add(&Overrides::new(), "mute", "main", "Ctrl+K").unwrap_err();
    let msg = clash.to_string();
    assert!(msg.contains("Commands"), "{msg}");
    assert!(msg.contains("Everywhere"), "{msg}");
}

#[test]
fn transit_and_intentions_dashboards_organization_states_resolve() {
    let none = Overrides::new();
    assert_eq!(action_for("transit", "J", &none, all()), Some("transit-down"));
    assert_eq!(action_for("transit", "K", &none, all()), Some("transit-up"));
    assert_eq!(action_for("transit", "Return", &none, all()), Some("transit-enter"));
    assert_eq!(action_for("transit", "Escape", &none, all()), Some("escape"));
    for surface in ["artifacts", "intentions", "dashboards", "organization"] {
        assert_eq!(action_for(surface, "F5", &none, all()), Some("refresh"), "{surface}");
        assert_eq!(action_for(surface, "Escape", &none, all()), Some("escape"), "{surface}");
        assert_eq!(action_for(surface, "?", &none, all()), Some("help-keys"), "{surface}");
    }
    assert_eq!(action_for("artifacts-search", "Escape", &none, all()), Some("escape"));
    assert_eq!(action_for("artifacts-search", "?", &none, all()), None);
    assert_eq!(action_for("intentions-search", "Escape", &none, all()), Some("escape"));
    assert_eq!(action_for("intentions-search", "?", &none, all()), None);
}

#[test]
fn context_name_returns_known_labels_and_falls_back_for_unknown() {
    assert_eq!(context_name("main"), "Everywhere");
    assert_eq!(context_name("pane"), "Chat");
    assert_eq!(context_name("sidebar"), "Explorer");
    assert_eq!(context_name("transit"), "Backend picker");
    assert_eq!(context_name("custom-unknown"), "custom-unknown");
}

#[test]
fn import_rejects_malformed_json_unknown_fields_and_reserved_add() {
    assert!(import("not json").is_err());
    assert!(import(r#"{"version": 2, "bindings": {}, "extra": 1}"#).is_err());
    assert!(import(r#"{"version": 2, "bindings": {"mute": {"main": {"add": ["Ctrl+C"]}}}}"#).is_err());
    // Removing a reserved default (Ctrl+C on stop-agent) is allowed.
    let ok = import(r#"{"version": 2, "bindings": {"stop-agent": {"workspace": {"remove": ["Ctrl+C"]}}}}"#).unwrap();
    assert_eq!(action_for("pane", "Ctrl+C", &ok, all()), None);
    assert_eq!(action_for("pane", "Ctrl+.", &ok, all()), Some("stop-agent"));
}

#[test]
fn remove_then_readd_default_restores_clean_overrides() {
    let removed = remove(&Overrides::new(), "mute", "main", "Ctrl+M");
    assert_eq!(action_for("pane", "Ctrl+M", &removed, all()), None);
    let restored = add(&removed, "mute", "main", "Ctrl+M").unwrap();
    assert!(restored.is_empty(), "re-adding a removed default should tidy overrides back to empty");
    assert_eq!(action_for("pane", "Ctrl+M", &restored, all()), Some("mute"));
}

#[test]
fn escape_never_stops_an_agent_in_any_state() {
    let none = Overrides::new();
    for state in STATES {
        assert_ne!(action_for(state, "Escape", &none, all()), Some("stop-agent"), "{state}: Escape must never map to stop-agent");
        for binding in resolve(state, &none, Some(all())) {
            if binding.action == "escape" || binding.keys.iter().any(|k| k == "Escape") {
                assert!(!binding.label.to_ascii_lowercase().contains("stop"), "{state}: Escape binding must not be labeled Stop ({:?})", binding.label);
            }
        }
    }
    for state in ["pane", "composer", "sidebar"] {
        assert_eq!(action_for(state, "Ctrl+.", &none, all()), Some("stop-agent"), "{state}: explicit Ctrl+. still stops an agent");
    }
}
