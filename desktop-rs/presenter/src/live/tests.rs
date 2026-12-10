use std::collections::HashSet;

use clarp_core::json::Object;
use clarp_core::live::LiveView;
use clarp_core::live_present::{Entry, Kind};
use clarp_core::presentation::{ALWAYS_VISIBLE, GROUPED, GROUP_OLD, HIDE_WHEN_DONE};
use clarp_core::protocol::{Agent, Message};

use super::*;
use crate::ports::LiveDataPort;

#[derive(Default)]
struct FakeLivePort {
    active: bool,
    view: Option<LiveView>,
    explanations: bool,
    activity_mode: i32,
    main_turn_line: Option<String>,
    coordination_hidden: bool,
    chat_view_conv: bool,
    agent: Option<Agent>,
    rows: Vec<Message>,
    narrator: bool,
    summaries: bool,
    read_into: bool,
}

impl LiveDataPort for FakeLivePort {
    fn live_active(&self, _session: &str) -> bool {
        self.active
    }
    fn live_view(&self, _session: &str) -> Option<&LiveView> {
        self.view.as_ref()
    }
    fn tool_explanations_enabled(&self, _session: &str) -> bool {
        self.explanations
    }
    fn chat_activity_mode(&self, _session: &str) -> i32 {
        self.activity_mode
    }
    fn chat_main_turn_line(&self, _session: &str) -> Option<String> {
        self.main_turn_line.clone()
    }
    fn conversation_coordination_hidden(&self, _session: &str) -> bool {
        self.coordination_hidden
    }
    fn chat_view_conversation(&self, _session: &str) -> bool {
        self.chat_view_conv
    }
    fn find_agent(&self, _session: &str) -> Option<&Agent> {
        self.agent.as_ref()
    }
    fn conversation_rows(&self, _session: &str) -> Option<&[Message]> {
        Some(&self.rows)
    }
    fn narrator_active(&self) -> bool {
        self.narrator
    }
    fn explanation_for(&self, _session: &str, _tool: &Object) -> String {
        String::new()
    }
    fn log_turn_summary(&self) -> bool {
        self.summaries
    }
    fn read_into(&self) -> bool {
        self.read_into
    }
}

#[test]
fn only_a_working_row_shimmers_in_its_kinds_tone() {
    for status in ["running", "pending"] {
        for kind in [Kind::Tool, Kind::Explore, Kind::Plan, Kind::Diff, Kind::Fold] {
            assert_eq!(shimmer(kind, status), "accent", "{kind:?} {status}");
        }
        for kind in [Kind::Reasoning, Kind::Compaction] {
            assert_eq!(shimmer(kind, status), "muted", "{kind:?} {status}");
        }
        assert_eq!(shimmer(Kind::Message, status), "");
    }
    for status in ["completed", "failed", "interrupted", ""] {
        for kind in [
            Kind::Tool,
            Kind::Explore,
            Kind::Reasoning,
            Kind::Compaction,
            Kind::Plan,
            Kind::Diff,
            Kind::Fold,
        ] {
            assert_eq!(shimmer(kind, status), "", "{kind:?} {status}");
        }
    }
}

#[test]
fn the_shimmer_is_readable_and_visible_in_every_theme() {
    use clarp_core::reading_theme::{contrast, themes};
    let mut seen = Vec::new();
    for theme in themes() {
        let id = theme
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();
        let window = theme
            .get("window")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        for tone in ["accent", "mutedText"] {
            let (low, high) =
                shimmer_colours(theme, tone).unwrap_or_else(|| panic!("{id} has a {tone} shimmer"));
            assert!(
                contrast(&low, window) >= 3.0,
                "{id} {tone}: rest {low} on {window} is {:.2}:1",
                contrast(&low, window)
            );
            assert!(
                contrast(&high, window) >= 3.0,
                "{id} {tone}: glow {high} on {window} is {:.2}:1",
                contrast(&high, window)
            );
            assert!(
                contrast(&low, &high) >= 1.5,
                "{id} {tone}: glow {high} vs {low} is {:.2}:1",
                contrast(&low, &high)
            );
        }
        seen.push(id);
    }
    for id in ["hacker", "word", "sepia"] {
        assert!(seen.iter().any(|s| s == id));
    }
}

#[test]
fn the_pacer_reveals_a_running_message_and_shows_a_settled_one_whole() {
    let mut pacer = Pacer::default();
    let text = "Let me look at the parser and its tests.";
    assert_eq!(pacer.visible("live:a", text, true), "");
    assert!(pacer.behind("live:a", text));
    let targets = vec![("live:a".to_owned(), 0, text.to_owned())];
    let mut frames = 0;
    while pacer.advance(&targets) {
        frames += 1;
        let shown = pacer.visible("live:a", text, true);
        assert!(text.starts_with(shown) && shown.len() < text.len());
    }
    assert_eq!(pacer.visible("live:a", text, true), text);
    assert!(!pacer.behind("live:a", text));
    assert!(frames >= 2);
    assert!(pacer.frames("live:a") >= 2);
    assert_eq!(pacer.visible("live:b", text, false), text);
}

#[test]
fn pacer_evicts_oldest_entries_beyond_bound() {
    let mut pacer = Pacer::default();
    for i in 0..(MAX_PACER_ENTRIES + 24) {
        let key = format!("live:msg:{i}");
        let _ = pacer.visible(&key, "hello world", false);
    }
    assert!(pacer.len() <= MAX_PACER_ENTRIES);
    assert!(!pacer.contains("live:msg:0"));
    assert!(pacer.contains(&format!("live:msg:{}", MAX_PACER_ENTRIES + 23)));
}

#[test]
fn folds_running_matches_grouped_and_hide_when_done_modes() {
    assert!(folds_running(GROUPED));
    assert!(folds_running(HIDE_WHEN_DONE));
    assert!(!folds_running(ALWAYS_VISIBLE));
    assert!(!folds_running(GROUP_OLD));
}

#[test]
fn signature_changes_whenever_visible_entry_fields_change() {
    let base = Entry {
        key: "live:t".into(),
        kind: Kind::Tool,
        status: "running".into(),
        title: "Cargo".into(),
        meta: "2s".into(),
        ..Entry::default()
    };
    let mut changed = base.clone();
    changed.meta = "3s".into();
    assert_ne!(signature(&base), signature(&changed));
    let mut expanded = base.clone();
    expanded.expanded = true;
    assert_ne!(signature(&base), signature(&expanded));
}

#[test]
fn inactive_port_returns_none_and_not_ticking() {
    let port = FakeLivePort::default();
    assert!(present_unpaced(&port, "s1", &[], &HashSet::new(), 1_000, "Ctrl+.").is_none());
    assert_eq!(status_line(&port, "s1", 1_000, "Ctrl+."), (String::new(), false, String::new()));
    assert!(!ticking(&port, "s1"));
    assert!(!running_box_shown(&port, "s1"));
    assert!(!veils(&port, "s1"));
}

#[test]
fn veils_reflects_hidden_coordination_flag() {
    let port = FakeLivePort {
        coordination_hidden: true,
        ..FakeLivePort::default()
    };
    assert!(veils(&port, "s1"));
}
