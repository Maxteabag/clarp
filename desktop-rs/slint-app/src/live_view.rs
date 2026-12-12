//! Thin Slint adapter for live items in a pane (docs/live-items.md §7).
//!
//! Pure live-turn presentation, history folding, status-line projection,
//! shimmer calculations, and [`Pacer`] word reveal live in
//! [`clarp_presenter::live`]; this module keeps only Slint `MessageRow`/`LiveRow`
//! conversion, `MessageBlock` caching, and `slint::Timer` pacing/ticking.

use std::collections::HashSet;
use std::time::Duration;

use clarp_core::live_present::{Entry, Kind, Presented};
use clarp_core::protocol::Message;
use clarp_engine::Engine;
use clarp_presenter::live as presenter;
use slint::{ModelRc, SharedString, VecModel};

#[allow(unused_imports)]
pub(crate) use clarp_presenter::live::{
    Pacer, folds_running, shimmer, shimmer_colours, signature,
};

use crate::{LiveRow, MessageRow};

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

pub(crate) fn present(
    engine: &Engine,
    session: &str,
    rows: &[Message],
    expanded: &HashSet<String>,
) -> Option<Presented> {
    let stop = stop_key(engine);
    let mut presented =
        presenter::present_unpaced(engine, session, rows, expanded, now_ms(), &stop)?;
    pace(&mut presented);
    Some(presented)
}

#[cfg(feature = "e2e")]
pub(crate) fn veils(engine: &Engine, session: &str) -> bool {
    presenter::veils(engine, session)
}

pub(crate) fn conversation_view(engine: &Engine, session: &str, rows: &[Message]) -> bool {
    presenter::conversation_view(engine, session, rows)
}

pub(crate) fn stall_words(engine: &Engine, session: &str) -> Option<String> {
    presenter::stall_words(engine, session, now_ms())
}

pub(crate) fn running_box_shown(engine: &Engine, session: &str) -> bool {
    presenter::running_box_shown(engine, session)
}

pub(crate) fn history(
    engine: &Engine,
    session: &str,
    rows: &[Message],
    expanded: &HashSet<String>,
    live: Option<&Presented>,
) -> clarp_core::history_fold::Folded {
    presenter::history(engine, session, rows, expanded, live)
}

pub(crate) fn status(engine: &Engine, session: &str) -> (String, bool, String) {
    status_with_stop_key(engine, session, None)
}

pub(crate) fn status_with_stop_key(
    engine: &Engine,
    session: &str,
    stop: Option<&str>,
) -> (String, bool, String) {
    let owned;
    let key = match stop {
        Some(s) => s,
        None => {
            owned = stop_key(engine);
            &owned
        }
    };
    let (line, busy, key) = presenter::status_line(engine, session, now_ms(), key);
    (engine.tier_status(session, line), busy, key)
}

pub(crate) fn stop_key(engine: &Engine) -> String {
    crate::keymap::shown("composer", "stop-agent", &crate::commands::overrides_of(engine))
        .unwrap_or_default()
}

pub(crate) fn ticking(engine: &Engine, session: &str) -> bool {
    presenter::ticking(engine, session)
}

pub(crate) fn row(entry: &Entry, blocks: Vec<crate::MessageBlock>) -> MessageRow {
    let message = entry.kind == Kind::Message;
    let tone = shimmer(entry.kind, &entry.status);
    let title = crate::view::one_line(&entry.title);
    let secondary = crate::view::one_line(&entry.secondary);
    let letters: Vec<SharedString> = if tone.is_empty() {
        Vec::new()
    } else {
        let mut buf = [0u8; 4];
        title
            .chars()
            .map(|c| SharedString::from(&*c.encode_utf8(&mut buf)))
            .collect()
    };
    let has_rich_text = blocks
        .iter()
        .any(|b| matches!(b.kind.as_str(), "prose" | "heading" | "quote") && !b.plain);
    let can_open_panel = message
        && (blocks.len() > 1
            || blocks
                .iter()
                .any(|b| matches!(b.kind.as_str(), "code" | "table")));
    let blocks = crate::view::coalesce_plain_prose(blocks);
    MessageRow {
        id: entry.key.clone().into(),
        author: if message { "assistant" } else { "live" }.into(),
        spoken: entry.spoken_text.clone().into(),
        blocks: if blocks.is_empty() {
            ModelRc::default()
        } else {
            ModelRc::new(VecModel::from(blocks))
        },
        has_rich_text,
        can_open_panel,
        stamp: SharedString::new(),
        meta: SharedString::new(),
        pending: false,
        status_due: false,
        failed: false,
        failure: SharedString::new(),
        stopped: false,
        activity_label: SharedString::new(),
        group_id: SharedString::new(),
        expanded: false,
        tools: ModelRc::default(),
        cells: ModelRc::default(),
        artifacts: ModelRc::default(),
        live: LiveRow {
            kind: entry.kind.name().into(),
            key: entry.key.clone().into(),
            status: entry.status.clone().into(),
            title: title.into(),
            meta: entry.meta.clone().into(),
            secondary: secondary.into(),
            reserve: entry.reserve_secondary,
            explaining: entry.explaining,
            lines: if entry.lines.is_empty() {
                ModelRc::default()
            } else {
                ModelRc::new(VecModel::from(
                    entry
                        .lines
                        .iter()
                        .map(|l| SharedString::from(l.as_str()))
                        .collect::<Vec<_>>(),
                ))
            },
            more: entry.more.clone().into(),
            text: entry.text.clone().into(),
            expandable: entry.expandable,
            expanded: entry.expanded,
            shimmer: tone.into(),
            letters: if letters.is_empty() {
                ModelRc::default()
            } else {
                ModelRc::new(VecModel::from(letters))
            },
            stop: entry.stop.clone().into(),
        },
        receipt: crate::ReceiptRow::default(),
        prompt: crate::PromptRow::default(),
        work_key: SharedString::new(),
        work_open: false,
        work_box: SharedString::new(),
        error: crate::ErrorCard::default(),
    }
}

pub(crate) fn message_blocks(text: &str) -> Vec<crate::MessageBlock> {
    clarp_engine::blocks::blocks(text)
        .iter()
        .map(|b| crate::view::message_block(b, false))
        .collect()
}

/// A streaming message's blocks, cached per item so committed paragraphs are
/// parsed and styled once and only the growing tail is reparsed.
#[derive(Default)]
pub(crate) struct BlockCache {
    entries: std::collections::HashMap<String, (String, Vec<crate::MessageBlock>)>,
    pub(crate) parsed: usize,
}

impl BlockCache {
    pub(crate) fn blocks(&mut self, key: &str, text: &str) -> Vec<crate::MessageBlock> {
        let point = clarp_core::stream_text::commit_point(text);
        if self.entries.len() > 64 && !self.entries.contains_key(key) {
            self.entries.clear();
        }
        let entry = self.entries.entry(key.to_owned()).or_default();
        if !text.starts_with(entry.0.as_str()) || entry.0.len() > point {
            *entry = Default::default();
        }
        if point > entry.0.len() {
            let fresh = &text[entry.0.len()..point];
            self.parsed += fresh.len();
            entry.1.extend(message_blocks(fresh));
            entry.0 = text[..point].to_owned();
        }
        let tail = &text[point..];
        self.parsed += tail.len();
        let mut blocks = entry.1.clone();
        blocks.extend(message_blocks(tail));
        blocks
    }
}

thread_local! {
    pub(crate) static BLOCKS: std::cell::RefCell<BlockCache> = std::cell::RefCell::default();
    pub(crate) static PACER: std::cell::RefCell<Pacer> = std::cell::RefCell::default();
    static PACING: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
    static TARGETS: std::cell::RefCell<Vec<(String, usize, String)>> = const { std::cell::RefCell::new(Vec::new()) };
    static TICKER: std::cell::RefCell<Option<slint::Timer>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn pace(presented: &mut Presented) {
    let mut targets = Vec::new();
    PACER.with(|p| {
        let mut pacer = p.borrow_mut();
        for entry in presented
            .entries
            .iter_mut()
            .filter(|e| e.kind == Kind::Message)
        {
            let running = entry.status == "running" || entry.status == "pending";
            let full = std::mem::take(&mut entry.text);
            entry.text = pacer.visible(&entry.key, &full, running).to_owned();
            if pacer.behind(&entry.key, &full) {
                targets.push((entry.key.clone(), 0, full));
            }
        }
    });
    let behind = !targets.is_empty();
    TARGETS.with(|t| *t.borrow_mut() = targets);
    PACING.with(|p| {
        let mut pacing = p.borrow_mut();
        match (behind, pacing.is_some()) {
            (true, false) => {
                let timer = slint::Timer::default();
                timer.start(slint::TimerMode::Repeated, Duration::from_millis(33), || {
                    let targets = TARGETS.with(|t| t.borrow().clone());
                    PACER.with(|p| p.borrow_mut().advance(&targets));
                    if let Some(app) = crate::app() {
                        app.tick_live();
                    }
                });
                *pacing = Some(timer);
            }
            (false, true) => *pacing = None,
            _ => {}
        }
    });
}

pub(crate) fn cached_blocks(entry: &Entry) -> Vec<crate::MessageBlock> {
    if entry.kind != Kind::Message {
        return Vec::new();
    }
    BLOCKS.with(|b| b.borrow_mut().blocks(&entry.key, &entry.text))
}

pub(crate) fn keep_ticking(running: bool) {
    TICKER.with(|t| {
        let mut ticker = t.borrow_mut();
        match (running, ticker.is_some()) {
            (true, false) => {
                let timer = slint::Timer::default();
                timer.start(slint::TimerMode::Repeated, Duration::from_millis(500), || {
                    if let Some(app) = crate::app() {
                        app.tick_live();
                    }
                });
                *ticker = Some(timer);
            }
            (false, true) => *ticker = None,
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{BlockCache, message_blocks, row};
    use clarp_core::live_present::{Entry, Kind};
    use slint::Model;

    #[test]
    fn a_streaming_message_parses_only_its_tail() {
        let paragraphs: Vec<String> = (0..20)
            .map(|i| format!("Paragraph {i} says **something** with `code` in it."))
            .collect();
        let full = paragraphs.join("\n\n") + "\n\n```sh\ncargo test\n```\n\nDone.";
        let mut cache = BlockCache::default();
        let (mut whole, mut end) = (0, 0);
        while end < full.len() {
            end = (end + 7).min(full.len());
            while !full.is_char_boundary(end) {
                end += 1;
            }
            cache.blocks("live:m", &full[..end]);
            whole += end;
        }
        assert!(cache.parsed * 5 < whole);
        let cached = cache.blocks("live:m", &full);
        let fresh = message_blocks(&full);
        let kinds = |blocks: &[crate::MessageBlock]| {
            let mut kinds: Vec<String> = blocks.iter().map(|b| b.kind.to_string()).collect();
            kinds.dedup_by(|a, b| a == "prose" && b == "prose");
            kinds
        };
        assert_eq!(kinds(&cached), kinds(&fresh));
        assert_eq!(cached.iter().filter(|b| b.kind == "prose").count(), 21);
    }

    #[test]
    fn a_running_row_carries_its_letters_and_single_line_title() {
        let running = Entry {
            key: "live:t".into(),
            kind: Kind::Tool,
            status: "running".into(),
            title: "Running python3\nprint(1)".into(),
            secondary: "line1\nline2".into(),
            ..Entry::default()
        };
        let built = row(&running, Vec::new());
        assert_eq!(built.live.shimmer, "accent");
        assert_eq!(built.live.title, "Running python3 print(1)");
        assert_eq!(built.live.secondary, "line1 line2");
        let letters: Vec<String> = built.live.letters.iter().map(|l| l.to_string()).collect();
        assert_eq!(letters.concat(), built.live.title.as_str());
        let done = row(&Entry { status: "completed".into(), ..running }, Vec::new());
        assert_eq!(done.live.shimmer, "");
        assert_eq!(done.live.letters.row_count(), 0);
    }
}
