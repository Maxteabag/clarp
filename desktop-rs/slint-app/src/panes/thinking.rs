//! Folding consecutive thinking/tool steps into compact summary rows.

use crate::view::Shown;
use crate::{App, MessageRow};

use super::*;

impl App {
    /// Groups runs of 2+ consecutive un-folded reasoning/explore/tool live rows
    /// within a turn into one calm collapsible Thinking & Work accordion row
    /// (preserving failed/interrupted steps, existing `live:fold:` groups, and
    /// individual rows belonging to an expanded `live:fold:` group).
    pub(super) fn fold_thinking_runs(&self, pane: &mut PaneState, fresh: &mut Vec<Shown>, rows: &mut Vec<MessageRow>) {
        if rows.len() < 2 {
            return;
        }
        let expanded = self.expanded.borrow();
        let mut out_fresh: Vec<Shown> = Vec::with_capacity(fresh.len());
        let mut out_rows: Vec<MessageRow> = Vec::with_capacity(rows.len());
        let taken_fresh = std::mem::take(fresh);
        let taken_rows = std::mem::take(rows);
        let mut iter = taken_fresh.into_iter().zip(taken_rows).peekable();
        let mut in_open_fold = false;

        while let Some((s, r)) = iter.next() {
            if r.author == "live" && r.live.kind == "fold" {
                in_open_fold = r.live.expanded;
                out_fresh.push(s);
                out_rows.push(r);
                continue;
            }
            if r.author == "user" || (r.author == "assistant" && r.live.key.is_empty()) {
                in_open_fold = false;
            }
            if in_open_fold || !is_foldable_thinking_row(&r) {
                out_fresh.push(s);
                out_rows.push(r);
                continue;
            }
            let mut run = vec![(s, r)];
            while let Some((_, next_r)) = iter.peek() {
                if is_foldable_thinking_row(next_r) {
                    if let Some(pair) = iter.next() {
                        run.push(pair);
                    }
                } else {
                    break;
                }
            }
            if run.len() < 2 {
                let (s0, r0) = run.pop().expect("single item run");
                out_fresh.push(s0);
                out_rows.push(r0);
                continue;
            }
            let first_key = run[0].1.live.key.to_string();
            let group_key = format!("think-group:{first_key}");
            let is_open = expanded.contains(&group_key);
            let steps: Vec<ThinkingStep> = run
                .iter()
                .map(|(_, row)| ThinkingStep {
                    kind: row.live.kind.to_string(),
                    title: row.live.title.to_string(),
                    secondary: row.live.secondary.to_string(),
                    status: row.live.status.to_string(),
                })
                .collect();
            let summary = summarize_thinking_group(&steps);
            let entry = clarp_core::live_present::Entry {
                key: group_key.clone(),
                kind: clarp_core::live_present::Kind::Fold,
                status: if summary.running { "running".into() } else { "completed".into() },
                title: summary.title,
                secondary: summary.phase_summary,
                lines: if is_open { summary.step_lines } else { Vec::new() },
                expandable: true,
                expanded: is_open,
                ..Default::default()
            };
            let mut row = pane.rows.live_row(&entry);
            row.live.kind = "thinking_group".into();
            let mut shown = live_source(&entry);
            shown.2 = format!("{}|tg|{}|{}", shown.2, is_open, steps.len());
            out_fresh.push(shown);
            out_rows.push(row);
        }

        *fresh = out_fresh;
        *rows = out_rows;
    }
}

/// One live step considered for collapsible Thinking & Work accordion grouping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ThinkingStep {
    pub kind: String,
    pub title: String,
    pub secondary: String,
    pub status: String,
}

/// Summary produced when folding a consecutive run of thinking/tool steps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ThinkingGroupSummary {
    pub title: String,
    pub phase_summary: String,
    pub step_lines: Vec<String>,
    pub running: bool,
}

fn is_foldable_thinking_row(row: &MessageRow) -> bool {
    row.author == "live"
        && matches!(row.live.kind.as_str(), "reasoning" | "explore" | "tool")
        && !matches!(row.live.status.as_str(), "failed" | "interrupted" | "stalled")
        && !row.live.key.starts_with("live:fold:")
        && row.work_box.is_empty()
}

/// Summarizes a consecutive run of reasoning, explore, and tool steps into one
/// calm collapsible Thinking & Work accordion header, live phase summary, and
/// expandable individual step lines.
pub(crate) fn summarize_thinking_group(steps: &[ThinkingStep]) -> ThinkingGroupSummary {
    let running = steps.iter().any(|s| matches!(s.status.as_str(), "running" | "pending"));
    let count = steps.len();
    let title = if running {
        format!("Thinking · {count} steps")
    } else {
        format!("Thought · {count} steps")
    };

    let mut reasoning_n = 0usize;
    let mut explore_n = 0usize;
    let mut tool_n = 0usize;
    let mut step_lines = Vec::with_capacity(count);
    for step in steps {
        match step.kind.as_str() {
            "reasoning" => reasoning_n += 1,
            "explore" => explore_n += 1,
            _ => tool_n += 1,
        }
        let glyph = if matches!(step.status.as_str(), "running" | "pending") {
            "●"
        } else {
            "✓"
        };
        let detail = if !step.secondary.is_empty() {
            format!("{glyph} {} · {}", step.title, step.secondary)
        } else {
            format!("{glyph} {}", step.title)
        };
        step_lines.push(detail);
    }

    let phase_summary = if running {
        steps
            .iter()
            .rev()
            .find(|s| matches!(s.status.as_str(), "running" | "pending"))
            .map(|s| s.title.clone())
            .unwrap_or_default()
    } else {
        let mut parts = Vec::new();
        if reasoning_n > 0 {
            parts.push(if reasoning_n == 1 { "1 thought".to_owned() } else { format!("{reasoning_n} thoughts") });
        }
        if explore_n > 0 {
            parts.push(if explore_n == 1 { "1 explore".to_owned() } else { format!("{explore_n} explores") });
        }
        if tool_n > 0 {
            parts.push(if tool_n == 1 { "1 tool".to_owned() } else { format!("{tool_n} tools") });
        }
        parts.join(" · ")
    };

    ThinkingGroupSummary { title, phase_summary, step_lines, running }
}

#[cfg(test)]
mod thinking_group_tests {
    use super::{ThinkingStep, summarize_thinking_group};

    #[test]
    pub(super) fn summarizes_settled_thinking_and_tool_steps() {
        let steps = vec![
            ThinkingStep { kind: "reasoning".into(), title: "Planning refactor".into(), secondary: String::new(), status: "completed".into() },
            ThinkingStep { kind: "explore".into(), title: "Explored 3 files".into(), secondary: String::new(), status: "completed".into() },
            ThinkingStep { kind: "tool".into(), title: "Ran cargo check".into(), secondary: "ok".into(), status: "completed".into() },
        ];
        let summary = summarize_thinking_group(&steps);
        assert!(!summary.running);
        assert_eq!(summary.title, "Thought · 3 steps");
        assert_eq!(summary.phase_summary, "1 thought · 1 explore · 1 tool");
        assert_eq!(summary.step_lines.len(), 3);
        assert!(summary.step_lines[2].contains("Ran cargo check · ok"));
    }

    #[test]
    pub(super) fn summarizes_live_streaming_phase_while_running() {
        let steps = vec![
            ThinkingStep { kind: "reasoning".into(), title: "Inspecting layout".into(), secondary: String::new(), status: "completed".into() },
            ThinkingStep { kind: "tool".into(), title: "Running test suite".into(), secondary: String::new(), status: "running".into() },
        ];
        let summary = summarize_thinking_group(&steps);
        assert!(summary.running);
        assert_eq!(summary.title, "Thinking · 2 steps");
        assert_eq!(summary.phase_summary, "Running test suite");
        assert!(summary.step_lines[1].starts_with("● "));
    }
}
