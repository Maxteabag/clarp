use super::*;

fn feed(normal: &mut Normal, region: Region, keys: &[&str]) -> Vec<Outcome> {
    keys.iter().map(|k| normal.feed(region, k, false)).collect()
}

fn run(action: &'static str) -> Outcome {
    Outcome::Run { action, count: None }
}

#[test]
fn vim_keys_are_spelled_like_the_map() {
    assert_eq!(chord_of("j"), "J");
    assert_eq!(chord_of("J"), "Shift+J");
    assert_eq!(chord_of("<Space>"), "Space");
    assert_eq!(chord_of("["), "[");
    assert_eq!(chord_of("3"), "3");
    assert_eq!(vim_key("J"), "j");
    assert_eq!(vim_key("Shift+G"), "G");
    assert_eq!(vim_key("Space"), "Space");
    assert_eq!(vim_key("/"), "/");
}

#[test]
fn single_keys_and_sequences_run_their_actions() {
    let mut normal = Normal::default();
    assert_eq!(normal.feed(Region::Chat, "J", false), run("vim-down"));
    assert_eq!(normal.feed(Region::Chat, "K", false), run("vim-up"));
    assert_eq!(normal.feed(Region::Chat, "Shift+G", false), run("vim-bottom"));
    assert_eq!(feed(&mut normal, Region::Chat, &["G", "G"]), [Outcome::Pending, run("vim-top")]);
    assert_eq!(feed(&mut normal, Region::Chat, &["G", "T"]), [Outcome::Pending, run("next-workspace")]);
    assert_eq!(feed(&mut normal, Region::Chat, &["G", "Shift+T"]), [Outcome::Pending, run("previous-workspace")]);
    assert_eq!(feed(&mut normal, Region::Chat, &["Z", "O"]), [Outcome::Pending, run("vim-fold-open")]);
    assert_eq!(normal.feed(Region::Chat, "/", false), run("vim-search"));
    assert_eq!(normal.feed(Region::Chat, ":", false), run("vim-command"));
    assert_eq!(normal.feed(Region::Chat, "Y", false), run("vim-yank"));
    assert_eq!(normal.feed(Region::Chat, "]", false), run("vim-turn-next"));
    assert_eq!(normal.feed(Region::Chat, "H", false), run("focus-sidebar"));
    for key in ["I", "A", "O"] {
        assert_eq!(normal.feed(Region::Chat, key, false), run("vim-insert"), "{key} inserts");
    }
    // Capital J and K walk the cards; small j and k scroll.
    assert_eq!(normal.feed(Region::Chat, "Shift+K", false), run("artifact-previous"));
    assert_eq!(normal.feed(Region::Chat, "Shift+J", false), run("artifact-next"));
    assert!(!normal.pending());
}

#[test]
fn the_leader_reaches_every_window_action_without_ctrl() {
    let mut normal = Normal::default();
    for (keys, action) in [
        (&["Space", "Space"][..], "switcher"),
        (&["Space", "E"], "focus-sidebar"),
        (&["Space", "N"], "new"),
        (&["Space", "S"], "settings"),
        (&["Space", "K"], "edit-keymap"),
        (&["Space", "T"], "new-workspace"),
        (&["Space", "W", "V"], "split-right"),
        (&["Space", "W", "S"], "split-down"),
        (&["Space", "W", "Q"], "close-pane"),
        (&["Space", "W", "L"], "move-right"),
        (&["Space", "W", "C"], "close-workspace"),
        (&["Space", "/"], "search-messages"),
        (&["Space", "J"], "agent-processes"),
    ] {
        let outcomes = feed(&mut normal, Region::Chat, keys);
        assert_eq!(outcomes.last(), Some(&run(action)), "{keys:?}");
        assert!(outcomes[..keys.len() - 1].iter().all(|o| *o == Outcome::Pending), "{keys:?}: {outcomes:?}");
    }
    // The same from the explorer.
    assert_eq!(feed(&mut normal, Region::Explorer, &["Space", "S"]).last(), Some(&run("settings")));
    assert_eq!(feed(&mut normal, Region::Explorer, &["Space", "J"]).last(), Some(&run("agent-processes")));
}

#[test]
fn which_key_lists_what_may_follow() {
    let mut normal = Normal::default();
    assert_eq!(normal.feed(Region::Chat, "Space", false), Outcome::Pending);
    assert_eq!(normal.typed(), "Space");
    let next = normal.next(Region::Chat);
    assert!(next.contains(&("e".to_owned(), "Explorer".to_owned())), "{next:?}");
    assert!(next.contains(&("w".to_owned(), "Tabs and panes".to_owned())), "a group says what it holds: {next:?}");
    assert!(next.contains(&("Space".to_owned(), "Commands".to_owned())), "{next:?}");
    assert!(next.contains(&("j".to_owned(), "Jobs and helpers".to_owned())), "the leader shows the jobs: {next:?}");
    assert_eq!(normal.feed(Region::Chat, "W", false), Outcome::Pending);
    assert_eq!(normal.typed(), "Space w");
    assert!(normal.next(Region::Chat).contains(&("v".to_owned(), "Split right".to_owned())));
    assert_eq!(normal.feed(Region::Chat, "Escape", false), Outcome::Cancelled, "Escape drops the sequence");
    assert!(!normal.pending() && normal.next(Region::Chat).is_empty());
    // A key that continues nothing ends the sequence, and is used up.
    assert_eq!(feed(&mut normal, Region::Chat, &["G", "X"]), [Outcome::Pending, Outcome::Cancelled]);
    assert!(!normal.pending());
}

#[test]
fn counts_go_in_front() {
    let mut normal = Normal::default();
    assert_eq!(feed(&mut normal, Region::Chat, &["3", "J"]), [Outcome::Pending, Outcome::Run { action: "vim-down", count: Some(3) }]);
    assert_eq!(feed(&mut normal, Region::Chat, &["1", "2", "K"]).last(), Some(&Outcome::Run { action: "vim-up", count: Some(12) }));
    assert_eq!(feed(&mut normal, Region::Chat, &["2", "0", "J"]).last(), Some(&Outcome::Run { action: "vim-down", count: Some(20) }));
    assert_eq!(feed(&mut normal, Region::Chat, &["2", "G", "T"]).last(), Some(&Outcome::Run { action: "next-workspace", count: Some(2) }), "2gt is the second tab");
    assert_eq!(feed(&mut normal, Region::Explorer, &["3", "J"]).last(), Some(&Outcome::Run { action: "agent-next", count: Some(3) }));
    // 0 alone is no count; a count before a key vim does not have is dropped.
    assert_eq!(normal.feed(Region::Chat, "0", false), Outcome::Pass);
    assert_eq!(feed(&mut normal, Region::Chat, &["4", "F"]), [Outcome::Pending, Outcome::Pass]);
    assert!(!normal.pending());
}

#[test]
fn a_card_keeps_its_keys_and_other_keys_pass() {
    let mut normal = Normal::default();
    for key in ["J", "K", "O", "S", "2", "Right"] {
        assert_eq!(normal.feed(Region::Chat, key, true), Outcome::Pass, "{key} is the card's");
    }
    // Keys the vim map does not have stay the keyboard map's.
    for key in ["F", "E", "P", "Return", "Tab", "Escape", "Up", "Ctrl+K"] {
        assert_eq!(normal.feed(Region::Chat, key, false), Outcome::Pass, "{key}");
    }
    // The explorer's own: / filters and p previews there; l opens.
    assert_eq!(normal.feed(Region::Explorer, "/", false), Outcome::Pass);
    assert_eq!(normal.feed(Region::Explorer, "P", false), Outcome::Pass);
    assert_eq!(normal.feed(Region::Explorer, "L", false), run("vim-open"));
    assert_eq!(normal.feed(Region::Explorer, "J", false), run("agent-next"));
    assert_eq!(feed(&mut normal, Region::Explorer, &["Z", "C"]).last(), Some(&run("vim-fold-close")));
}

#[test]
fn ex_commands_parse() {
    assert_eq!(parse("q"), Ok(Ex::Run("close-pane")));
    assert_eq!(parse("quit"), Ok(Ex::Run("close-pane")));
    assert_eq!(parse("vs"), Ok(Ex::Run("split-right")));
    assert_eq!(parse("jobs"), Ok(Ex::Run("agent-processes")));
    assert_eq!(parse("proc"), Ok(Ex::Run("agent-processes")));
    assert_eq!(parse("processes"), Ok(Ex::Run("agent-processes")));
    assert_eq!(parse("vsplit"), Ok(Ex::Run("split-right")));
    assert_eq!(parse("sp"), Ok(Ex::Run("split-down")));
    assert_eq!(parse("tabnew"), Ok(Ex::TabNew(String::new())));
    assert_eq!(parse("tabnew  Review "), Ok(Ex::TabNew("Review".into())));
    assert_eq!(parse("tabn"), Ok(Ex::Run("next-workspace")));
    assert_eq!(parse("tabp"), Ok(Ex::Run("previous-workspace")));
    assert_eq!(parse("tabc"), Ok(Ex::Run("close-workspace")));
    assert_eq!(parse(" theme hacker"), Ok(Ex::Theme("hacker".into())));
    assert_eq!(parse("colo paper"), Ok(Ex::Theme("paper".into())));
    assert_eq!(parse("font +"), Ok(Ex::Font(Font::Larger)));
    assert_eq!(parse("font -"), Ok(Ex::Font(Font::Smaller)));
    assert_eq!(parse("font"), Ok(Ex::Font(Font::Picker)));
    assert_eq!(parse("font reset"), Ok(Ex::Font(Font::ThemeDefault)));
    assert_eq!(parse("font ="), Ok(Ex::Font(Font::Reset)));
    assert!(parse("font huge").is_err());
    // :set goes to the preferences as typed, which know every name.
    assert_eq!(parse("set novim"), Ok(Ex::Set("novim".into())));
    assert_eq!(parse("set fontsize+=2"), Ok(Ex::Set("fontsize+=2".into())));
    assert_eq!(parse("se timestamps!"), Ok(Ex::Set("timestamps!".into())));
    assert_eq!(parse("font 120%"), Ok(Ex::Font(Font::Zoom(120.0))));
    assert_eq!(parse("set theme=night"), Ok(Ex::Theme("night".into())));
    assert_eq!(parse("e rach"), Ok(Ex::Open("rach".into())));
    assert_eq!(parse("b Mike"), Ok(Ex::Open("Mike".into())));
    assert_eq!(parse("settings"), Ok(Ex::Run("settings")));
    assert_eq!(parse("noh"), Ok(Ex::NoHighlight));
    assert_eq!(parse("only"), Ok(Ex::Run("zoom")));
    assert_eq!(parse("help"), Ok(Ex::Run("edit-keymap")));
    assert_eq!(parse("frobnicate").unwrap_err(), "Not a command: frobnicate");
    assert!(parse("").is_err());
}

#[test]
fn tab_completes_commands_and_their_arguments() {
    let agents = vec!["Rachel".to_owned(), "Mike".to_owned()];
    let themes = vec!["hacker".to_owned(), "paper".to_owned(), "night".to_owned()];
    let tab = complete("tab", &agents, &themes);
    assert!(tab.contains(&"tabnew".to_owned()) && tab.contains(&"tabnext".to_owned()), "{tab:?}");
    assert_eq!(complete("theme h", &agents, &themes), ["theme hacker"]);
    assert_eq!(complete("colo ", &agents, &themes), ["colo hacker", "colo paper", "colo night"]);
    assert_eq!(complete("e ra", &agents, &themes), ["e Rachel"], "agent names, any case");
    assert!(complete("set no", &agents, &themes).contains(&"set novim".to_owned()));
    assert!(complete("set ti", &agents, &themes).contains(&"set timestamps".to_owned()));
    assert!(complete("zzz", &agents, &themes).is_empty());
}

#[test]
fn the_line_edits_completes_and_ends() {
    let choices = |text: &str| complete(text, &[], &["hacker".to_owned(), "hyperlegible".to_owned()]);
    let mut line = Line::new(':');
    for c in "theme h".chars() {
        let chord = if c == ' ' { "Space".to_owned() } else { c.to_uppercase().to_string() };
        assert_eq!(line.key(&chord, &c.to_string(), choices), LineOutcome::Editing);
    }
    assert_eq!(line.text, "theme h");
    line.key("Tab", "\t", choices);
    assert_eq!(line.text, "theme hacker");
    line.key("Tab", "\t", choices);
    assert_eq!(line.text, "theme hyperlegible", "Tab again: the next choice");
    line.key("Shift+Tab", "", choices);
    assert_eq!(line.text, "theme hacker", "Shift+Tab: back");
    line.key("Backspace", "", choices);
    assert_eq!(line.text, "theme hacke");
    assert!(line.choices.is_empty(), "editing forgets the choices");
    assert_eq!(line.key("Return", "\n", choices), LineOutcome::Done("theme hacke".into()));
    let mut empty = Line::new('/');
    assert_eq!(empty.key("Backspace", "", choices), LineOutcome::Cancelled, "Backspace on nothing closes it");
    let mut typed = Line::new('/');
    typed.key("X", "x", choices);
    assert_eq!(typed.key("Escape", "", choices), LineOutcome::Cancelled);
    // Ctrl and Alt chords type nothing.
    let mut held = Line::new(':');
    held.key("Ctrl+K", "k", choices);
    assert_eq!(held.text, "");
}

#[test]
fn search_finds_the_next_row_round_the_end_with_smart_case() {
    let texts: Vec<String> = ["hello world", "Deploy the Host", "nothing", "deploy again"].iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(find(&texts, "deploy", None, true), Some(1));
    assert_eq!(find(&texts, "deploy", Some(1), true), Some(3));
    assert_eq!(find(&texts, "deploy", Some(3), true), Some(1), "round the end");
    assert_eq!(find(&texts, "deploy", Some(3), false), Some(1));
    assert_eq!(find(&texts, "deploy", None, false), Some(3), "going back starts at the end");
    assert_eq!(find(&texts, "Deploy", Some(1), true), Some(1), "a capital matches case");
    assert_eq!(find(&texts, "absent", None, true), None);
    assert_eq!(find(&texts, "", None, true), None);
}

#[test]
fn turns_are_the_user_s_rows() {
    let authors: Vec<String> = ["user", "activity", "assistant", "user", "assistant", "user", "assistant"].iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(turn(&authors, Some(0), true), Some(3));
    assert_eq!(turn(&authors, Some(3), true), Some(5));
    assert_eq!(turn(&authors, Some(5), true), None, "no turn after the last");
    assert_eq!(turn(&authors, Some(4), false), Some(3));
    assert_eq!(turn(&authors, Some(3), false), Some(0));
    assert_eq!(turn(&authors, None, false), Some(5), "from the end, the last turn");
    assert_eq!(turn(&authors, None, true), Some(0));
}

#[test]
fn count_caps_at_9999_and_resets_on_escape() {
    let mut normal = Normal::default();
    for d in ["9", "9", "9", "9", "9"] {
        assert_eq!(normal.feed(Region::Chat, d, false), Outcome::Pending);
    }
    assert_eq!(normal.typed(), "9999");
    assert_eq!(normal.feed(Region::Chat, "J", false), Outcome::Run { action: "vim-down", count: Some(9999) });
    assert!(!normal.pending());

    assert_eq!(normal.feed(Region::Chat, "5", false), Outcome::Pending);
    assert_eq!(normal.feed(Region::Chat, "Escape", false), Outcome::Cancelled);
    assert!(!normal.pending());
    assert_eq!(normal.feed(Region::Chat, "Escape", false), Outcome::Pass);
}

#[test]
fn explorer_and_chat_region_specific_bindings_are_isolated() {
    let mut normal = Normal::default();
    assert_eq!(normal.feed(Region::Chat, "D", false), run("vim-half-down"));
    assert_eq!(normal.feed(Region::Chat, "U", false), run("vim-half-up"));
    assert_eq!(normal.feed(Region::Explorer, "D", false), Outcome::Pass);
    assert_eq!(normal.feed(Region::Explorer, "U", false), Outcome::Pass);
    assert_eq!(normal.feed(Region::Chat, "L", false), Outcome::Pass);
    assert_eq!(normal.feed(Region::Explorer, "L", false), run("vim-open"));
    assert_eq!(normal.feed(Region::Explorer, "K", false), run("agent-previous"));
}

#[test]
fn which_key_fold_and_go_groups_reflect_region() {
    let mut normal = Normal::default();
    assert_eq!(normal.feed(Region::Chat, "Z", false), Outcome::Pending);
    let chat_z = normal.next(Region::Chat);
    assert!(chat_z.iter().any(|(k, _)| k == "o"));
    assert!(chat_z.iter().any(|(k, _)| k == "c"));
    assert!(chat_z.iter().any(|(k, _)| k == "a"));
    let explorer_z = normal.next(Region::Explorer);
    assert!(explorer_z.iter().any(|(k, _)| k == "o"));
    assert!(explorer_z.iter().any(|(k, _)| k == "c"));
    assert!(!explorer_z.iter().any(|(k, _)| k == "a"), "z a is chat-only");
    normal.reset();
    assert!(normal.next(Region::Chat).is_empty());
}

#[test]
fn chord_of_handles_special_tokens_and_symbols() {
    assert_eq!(chord_of("<CR>"), "Return");
    assert_eq!(chord_of("<Esc>"), "Escape");
    assert_eq!(chord_of("<Space>"), "Space");
    assert_eq!(chord_of("?"), "?");
    assert_eq!(chord_of("="), "=");
    assert_eq!(vim_key("Ctrl+K"), "Ctrl+K");
    assert_eq!(vim_key("Shift+Tab"), "Shift+Tab");
}

#[test]
fn ex_parser_handles_bang_suffix_and_empty_arguments() {
    assert_eq!(parse("q!"), Ok(Ex::Run("close-pane")));
    assert_eq!(parse("e"), Ok(Ex::Run("switcher")));
    assert_eq!(parse("b"), Ok(Ex::Run("switcher")));
    assert!(parse("theme").is_err());
    assert!(parse("set").is_err());
    assert_eq!(parse("set colorscheme=paper"), Ok(Ex::Theme("paper".into())));
    assert_eq!(parse("font larger"), Ok(Ex::Font(Font::Larger)));
    assert_eq!(parse("font smaller"), Ok(Ex::Font(Font::Smaller)));
    assert_eq!(parse("font 0"), Ok(Ex::Font(Font::Reset)));
    assert_eq!(parse("font default"), Ok(Ex::Font(Font::ThemeDefault)));
    assert!(parse("font 0%").is_err());
    assert!(parse("font -50").is_err());
    assert!(parse("font NaN").is_err());
}

#[test]
fn complete_handles_font_and_unknown_command_arguments() {
    let font_all = complete("font ", &[], &[]);
    assert_eq!(font_all, vec!["font reset", "font +", "font -", "font ="]);
    assert_eq!(complete("font r", &[], &[]), vec!["font reset"]);
    assert!(complete("quit foo", &[], &[]).is_empty());
    assert!(complete("unknown arg", &[], &[]).is_empty());
    let themes = vec!["night".into(), "paper".into()];
    assert!(complete("set theme=", &[], &themes).contains(&"set theme=night".into()));
}

#[test]
fn line_ignores_control_characters_and_alt_chords_and_handles_empty_tab() {
    let empty_complete = |_: &str| Vec::<String>::new();
    let mut line = Line::new(':');
    assert_eq!(line.key("Tab", "\t", empty_complete), LineOutcome::Editing);
    assert_eq!(line.text, "");
    assert_eq!(line.key("Alt+X", "x", empty_complete), LineOutcome::Editing);
    assert_eq!(line.text, "");
    assert_eq!(line.key("Return", "\n", empty_complete), LineOutcome::Done(String::new()));
}

#[test]
fn search_and_turn_handle_empty_and_single_element_inputs() {
    let empty: Vec<String> = Vec::new();
    assert_eq!(find(&empty, "abc", None, true), None);
    assert_eq!(find(&empty, "abc", Some(0), false), None);
    assert_eq!(turn(&empty, None, true), None);
    assert_eq!(turn(&empty, None, false), None);
    let only_asst = vec!["assistant".to_owned(), "activity".to_owned()];
    assert_eq!(turn(&only_asst, None, true), None);
    assert_eq!(turn(&only_asst, None, false), None);
}
