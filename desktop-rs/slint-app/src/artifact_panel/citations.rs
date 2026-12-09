//! Inline citation extraction, Sources drawer, and auxiliary tool/diff/terminal tabs.

use std::path::PathBuf;

use serde_json::Value;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{
    App, AppWindow, ArtifactPanelBridge, CitationChip, PanelFileDiffItem, PanelSourceItem,
    PanelTerminalEntry,
};

use super::*;

fn trim_url_punctuation(url: &str) -> &str {
    url.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '"' | '\''))
}

fn clean_snippet(line: &str) -> String {
    let trimmed = line.trim().trim_start_matches(['-', '*', '>', '#', ' ']);
    if trimmed.chars().count() > 130 {
        let mut s: String = trimmed.chars().take(127).collect();
        s.push_str("...");
        s
    } else {
        trimmed.to_owned()
    }
}

fn citation_from_target(target: &str, explicit_title: &str, snippet: &str) -> Option<Citation> {
    let target = trim_url_punctuation(target.trim());
    if target.is_empty() {
        return None;
    }
    if let Some(rest) = target.strip_prefix("file://") {
        let (path_part, frag) = rest.split_once('#').unwrap_or((rest, ""));
        let basename = path_part
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or(path_part);
        let label = if !frag.is_empty() && (frag.starts_with('L') || frag.starts_with('l')) {
            format!("{basename}:{frag}")
        } else {
            basename.to_owned()
        };
        let title = if !explicit_title.trim().is_empty() {
            explicit_title.trim().to_owned()
        } else {
            path_part.to_owned()
        };
        return Some(Citation {
            kind: "file".into(),
            label,
            title,
            snippet: clean_snippet(snippet),
            target: target.to_owned(),
        });
    }
    if target.starts_with("https://") || target.starts_with("http://") {
        let parsed = url::Url::parse(target).ok()?;
        let host = parsed.host_str().unwrap_or_default().trim_start_matches("www.");
        if host.is_empty() {
            return None;
        }
        let title = if !explicit_title.trim().is_empty() {
            explicit_title.trim().to_owned()
        } else {
            let path = parsed.path().trim_matches('/');
            if path.is_empty() {
                host.to_owned()
            } else {
                format!("{host}/{path}")
            }
        };
        return Some(Citation {
            kind: "web".into(),
            label: host.to_owned(),
            title,
            snippet: clean_snippet(snippet),
            target: target.to_owned(),
        });
    }
    None
}

/// Extracts structured web (`https://`, `http://`) and local file (`file://`
/// with optional `#L12-L30` line range) citations from a Markdown reply,
/// skipping fenced code blocks and deduplicating targets in order of appearance.
pub fn extract_citations(markdown: &str) -> Vec<Citation> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut in_fence = false;

    for raw_line in markdown.lines() {
        let trimmed = raw_line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        // 1. Markdown links: [title](target)
        let bytes = raw_line.as_bytes();
        let mut cursor = 0usize;
        let mut covered: Vec<(usize, usize)> = Vec::new();
        while cursor < bytes.len() {
            let Some(open_br) = raw_line[cursor..].find('[') else { break };
            let open_br = cursor + open_br;
            let Some(close_br) = raw_line[open_br + 1..].find("](") else {
                cursor = open_br + 1;
                continue;
            };
            let close_br = open_br + 1 + close_br;
            let url_start = close_br + 2;
            let Some(close_par) = raw_line[url_start..].find(')') else {
                cursor = url_start;
                continue;
            };
            let close_par = url_start + close_par;
            let title = &raw_line[open_br + 1..close_br];
            let target = &raw_line[url_start..close_par];
            if let Some(cit) = citation_from_target(target, title, raw_line) {
                covered.push((url_start, close_par));
                if seen.insert(cit.target.clone()) {
                    out.push(cit);
                }
            }
            cursor = close_par + 1;
        }
        // 2. Bare https://, http://, or file:// URLs outside Markdown links.
        for scheme in ["https://", "http://", "file://"] {
            let mut pos = 0usize;
            while let Some(rel) = raw_line[pos..].find(scheme) {
                let start = pos + rel;
                let in_md_link = covered.iter().any(|&(a, b)| start >= a && start <= b);
                let end = raw_line[start..]
                    .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '`' | ')' | ']'))
                    .map(|e| start + e)
                    .unwrap_or(raw_line.len());
                if !in_md_link {
                    let token = &raw_line[start..end];
                    if let Some(cit) = citation_from_target(token, "", raw_line) {
                        if seen.insert(cit.target.clone()) {
                            out.push(cit);
                        }
                    }
                }
                pos = end.max(start + scheme.len());
            }
        }
    }
    out
}

/// Parses `file:///path/to/file.rs#L10-L25` into `(PathBuf, Option<(start, end)>)`.
pub fn parse_file_url(target: &str) -> Option<(PathBuf, Option<(usize, usize)>)> {
    let rest = target.strip_prefix("file://")?;
    let (raw_path, frag) = rest.split_once('#').unwrap_or((rest, ""));
    let decoded = raw_path.replace("%20", " ");
    if decoded.is_empty() {
        return None;
    }
    let range = if let Some(lines) = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l')) {
        if let Some((a, b)) = lines.split_once('-') {
            let start = a.trim_start_matches(['L', 'l']).parse::<usize>().ok()?;
            let end = b.trim_start_matches(['L', 'l']).parse::<usize>().ok().unwrap_or(start);
            Some((start, end.max(start)))
        } else {
            lines.parse::<usize>().ok().map(|n| (n, n))
        }
    } else {
        None
    };
    Some((PathBuf::from(decoded), range))
}

/// Stores freshly extracted citations for a pane's assistant messages and
/// returns `true` when the citation map changed (so `BlockBridge.sources-rev` bumps).
pub fn update_pane_citations(pane_id: &str, entries: Vec<(String, Vec<Citation>)>) -> bool {
    MESSAGE_CITATIONS.with(|map| {
        let mut map = map.borrow_mut();
        let mut changed = false;
        let next_ids: std::collections::HashSet<&str> = entries.iter().map(|(id, _)| id.as_str()).collect();
        let before_len = map.len();
        map.retain(|(p, id), _| p != pane_id || next_ids.contains(id.as_str()));
        if map.len() != before_len {
            changed = true;
        }
        for (msg_id, list) in entries {
            let key = (pane_id.to_owned(), msg_id);
            if map.get(&key) != Some(&list) {
                map.insert(key, list);
                changed = true;
            }
        }
        changed
    })
}

pub fn message_sources_count(pane_id: &str, message_id: &str) -> i32 {
    MESSAGE_CITATIONS.with(|map| {
        map.borrow()
            .get(&(pane_id.to_owned(), message_id.to_owned()))
            .map_or(0, |v| v.len() as i32)
    })
}

pub fn message_sources_chips(pane_id: &str, message_id: &str) -> Vec<CitationChip> {
    MESSAGE_CITATIONS.with(|map| {
        map.borrow()
            .get(&(pane_id.to_owned(), message_id.to_owned()))
            .map(|list| {
                list.iter()
                    .take(3)
                    .map(|c| CitationChip {
                        label: c.label.clone().into(),
                        kind: c.kind.clone().into(),
                        target: c.target.clone().into(),
                    })
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// Opens the right-hand Sources drawer focused on a specific assistant message's citations.
pub fn open_message_sources(app: &App, window: &AppWindow, pane_id: &str, message_id: &str) {
    let list = MESSAGE_CITATIONS.with(|map| {
        map.borrow()
            .get(&(pane_id.to_owned(), message_id.to_owned()))
            .cloned()
            .unwrap_or_default()
    });
    let title = clarp_core::tr!("Sources ({})", list.len());
    PINNED_SOURCES.with(|p| *p.borrow_mut() = Some((title.clone(), list.clone())));
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_aux_tab("sources".into());
    apply_sources_model(&bridge, &title, &list);
    sync_chat_artifacts(app, window);
    sync_aux_tabs(app, window);
    mark_panel_open(app, window);
    sync_webview(app, window);
    window.invoke_focus_artifact_panel();
}

/// Opens a cited source target: local `file://` targets open directly in Living
/// Canvas with line numbers; web URLs open in the system browser.
pub fn open_source_target(app: &App, window: &AppWindow, kind: &str, target: &str) {
    if kind == "file" || target.starts_with("file://") {
        if let Some((path, range)) = parse_file_url(target) {
            if let Ok(raw) = std::fs::read_to_string(&path) {
                let capped = if raw.len() > 256 * 1024 {
                    raw.chars().take(256 * 1024).collect::<String>()
                } else {
                    raw
                };
                let (shown_text, subtitle) = if let Some((start, end)) = range {
                    let all_lines: Vec<&str> = capped.lines().collect();
                    let lo = start.saturating_sub(1).min(all_lines.len());
                    let hi = end.min(all_lines.len()).max(lo);
                    let snippet = if lo < hi {
                        all_lines[lo..hi]
                            .iter()
                            .enumerate()
                            .map(|(i, l)| format!("{:>4} | {l}", lo + i + 1))
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        capped.clone()
                    };
                    let sub = if start == end {
                        format!("{} · L{start}", path.display())
                    } else {
                        format!("{} · L{start}-L{end}", path.display())
                    };
                    (snippet, sub)
                } else {
                    (capped, path.display().to_string())
                };
                let lang = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("text")
                    .to_owned();
                let title = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_owned();
                let block = MessageBlock {
                    kind: "code".into(),
                    language: lang.into(),
                    text: shown_text.into(),
                    ..MessageBlock::default()
                };
                show_block(app, window, block, TableRow::default(), ModelRc::default());
                let bridge = window.global::<ArtifactPanelBridge>();
                bridge.set_title(title.into());
                bridge.set_subtitle(subtitle.into());
                return;
            }
        }
    }
    crate::open_link(target);
}

fn apply_sources_model(bridge: &ArtifactPanelBridge<'_>, title: &str, list: &[Citation]) {
    let items: Vec<PanelSourceItem> = list
        .iter()
        .enumerate()
        .map(|(i, c)| PanelSourceItem {
            index: (i + 1) as i32,
            kind: c.kind.clone().into(),
            label: c.label.clone().into(),
            title: c.title.clone().into(),
            snippet: c.snippet.clone().into(),
            target: c.target.clone().into(),
        })
        .collect();
    let count = items.len() as i32;
    crate::model_sync::sync_model_rc(&bridge.get_source_items(), items, |m| {
        bridge.set_source_items(m)
    });
    if bridge.get_sources_count() != count {
        bridge.set_sources_count(count);
    }
    if bridge.get_sources_title() != title {
        bridge.set_sources_title(title.into());
    }
}

// =============================================================================
// Unified Tabbed Auxiliary Pane Sync (Diffs, Jobs, Terminal, Sources)
// =============================================================================

fn is_shell_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "bash" | "shell" | "run_command" | "exec_command" | "terminal" | "execute_command"
    ) || lower.contains("shell")
        || lower.contains("command")
}

fn is_file_edit_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "edit" | "write" | "edit_file" | "write_file" | "apply_patch" | "str_replace_editor" | "notebookedit"
    ) || lower.contains("edit_file")
        || lower.contains("write_file")
        || lower.contains("patch")
}

fn tool_input_string(tool: &Value, keys: &[&str]) -> String {
    let input = tool.get("input").or_else(|| tool.get("arguments")).unwrap_or(tool);
    for key in keys {
        if let Some(s) = input.get(*key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            return s.trim().to_owned();
        }
    }
    String::new()
}

fn tool_output_string(tool: &Value) -> String {
    for key in ["output", "result", "stdout", "detail", "content"] {
        if let Some(s) = tool.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
            let trimmed = s.trim();
            if trimmed.chars().count() > 1600 {
                let mut out: String = trimmed.chars().take(1597).collect();
                out.push_str("...");
                return out;
            }
            return trimmed.to_owned();
        }
    }
    String::new()
}

/// Refreshes the auxiliary Diffs, Jobs, Terminal, and Sources tabs for the
/// active session (called only while the side panel is open so closed panels
/// incur zero work).
pub fn sync_aux_tabs(app: &App, window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let session = app.active_session();
    let engine = app.engine.borrow();

    // 1. Diffs tab: code_change artifacts + file-edit tool calls in the active conversation.
    let mut diffs: Vec<PanelFileDiffItem> = Vec::new();
    if !session.is_empty() {
        for art in engine.artifacts_for_session(&session) {
            if art.get("type").and_then(Value::as_str) != Some("code_change") {
                continue;
            }
            let id = art.get("artifact_id").and_then(Value::as_str).unwrap_or_default().to_owned();
            let title = art
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Code change")
                .to_owned();
            let repo = art.get("repository").and_then(Value::as_str).unwrap_or_default().to_owned();
            let branch = art.get("branch").and_then(Value::as_str).unwrap_or_default();
            let path = if !branch.is_empty() && !repo.is_empty() {
                format!("{repo} · {branch}")
            } else {
                repo
            };
            let add_n = art.get("additions").and_then(Value::as_i64).unwrap_or(0);
            let del_n = art.get("deletions").and_then(Value::as_i64).unwrap_or(0);
            let files_n = art.get("files_changed").and_then(Value::as_i64).unwrap_or(0);
            let preview = art
                .get("diff")
                .and_then(Value::as_str)
                .map(|d| d.lines().take(10).collect::<Vec<_>>().join("\n"))
                .unwrap_or_default();
            diffs.push(PanelFileDiffItem {
                id: id.clone().into(),
                title: title.into(),
                path: path.into(),
                stats: if files_n > 0 { format!("{files_n} files") } else { String::new() }.into(),
                additions: if add_n > 0 { format!("+{add_n}") } else { String::new() }.into(),
                deletions: if del_n > 0 { format!("−{del_n}") } else { String::new() }.into(),
                preview: preview.into(),
                artifact_id: id.into(),
            });
        }

        // Also surface file-edit tool calls from the conversation.
        if let Some(conv) = engine.conversation(&session) {
            for msg in conv.rows().iter().rev() {
                for (ti, tool) in msg.tools.iter().enumerate() {
                    let name = tool
                        .get("name")
                        .or_else(|| tool.get("tool"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !is_file_edit_tool(name) {
                        continue;
                    }
                    let path = tool_input_string(tool, &["Path", "file_path", "path", "target_file"]);
                    let title = path
                        .rsplit('/')
                        .find(|s| !s.is_empty())
                        .unwrap_or(name)
                        .to_owned();
                    let summary = tool
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    let preview = tool_output_string(tool)
                        .lines()
                        .take(8)
                        .collect::<Vec<_>>()
                        .join("\n");
                    diffs.push(PanelFileDiffItem {
                        id: format!("tool:{}:{ti}", msg.id).into(),
                        title: title.into(),
                        path: path.into(),
                        stats: summary.into(),
                        additions: SharedString::new(),
                        deletions: SharedString::new(),
                        preview: preview.into(),
                        artifact_id: SharedString::new(),
                    });
                    if diffs.len() >= 40 {
                        break;
                    }
                }
                if diffs.len() >= 40 {
                    break;
                }
            }
        }
    }
    let diffs_count = diffs.len() as i32;
    if bridge.get_diffs_count() != diffs_count {
        bridge.set_diffs_count(diffs_count);
    }
    if bridge.get_aux_tab() == "diffs" {
        crate::model_sync::sync_model_rc(&bridge.get_file_diffs(), diffs, |m| {
            bridge.set_file_diffs(m)
        });
    }

    // 2. Jobs tab: background jobs & subagents for this session.
    let (jobs, helpers, jobs_total) = crate::processes_view::snapshot_for_session(&engine, &session);
    let jobs_count = jobs_total as i32;
    if bridge.get_jobs_count() != jobs_count {
        bridge.set_jobs_count(jobs_count);
    }
    if bridge.get_aux_tab() == "jobs" {
        crate::model_sync::sync_model_rc(&bridge.get_aux_jobs(), jobs, |m| bridge.set_aux_jobs(m));
        crate::model_sync::sync_model_rc(&bridge.get_aux_helpers(), helpers, |m| {
            bridge.set_aux_helpers(m)
        });
    }

    // 3. Terminal tab: recent shell command executions & outputs.
    let mut term: Vec<PanelTerminalEntry> = Vec::new();
    if !session.is_empty() {
        if let Some(conv) = engine.conversation(&session) {
            for msg in conv.rows().iter().rev() {
                for (ti, tool) in msg.tools.iter().enumerate().rev() {
                    let name = tool
                        .get("name")
                        .or_else(|| tool.get("tool"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !is_shell_tool(name) {
                        continue;
                    }
                    let cmd = tool_input_string(tool, &["CommandLine", "command", "cmd", "script"]);
                    let fallback = tool
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or(name)
                        .to_owned();
                    let command = if cmd.is_empty() { fallback } else { cmd };
                    let status = tool
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("completed")
                        .to_owned();
                    let output = tool_output_string(tool);
                    let stamp = chrono::DateTime::parse_from_rfc3339(&msg.timestamp)
                        .map(|t| t.with_timezone(&chrono::Local).format("%H:%M").to_string())
                        .unwrap_or_default();
                    term.push(PanelTerminalEntry {
                        id: format!("{}:{ti}", msg.id).into(),
                        command: command.into(),
                        status: status.into(),
                        output: output.into(),
                        stamp: stamp.into(),
                    });
                    if term.len() >= 30 {
                        break;
                    }
                }
                if term.len() >= 30 {
                    break;
                }
            }
        }
    }
    let term_count = term.len() as i32;
    if bridge.get_terminal_count() != term_count {
        bridge.set_terminal_count(term_count);
    }
    if bridge.get_aux_tab() == "terminal" {
        crate::model_sync::sync_model_rc(&bridge.get_terminal_entries(), term, |m| {
            bridge.set_terminal_entries(m)
        });
    }

    // 4. Sources tab: pinned message sources, or aggregated citations from the active chat.
    let pinned = PINNED_SOURCES.with(|p| p.borrow().clone());
    if let Some((title, list)) = pinned {
        apply_sources_model(&bridge, &title, &list);
    } else {
        let mut agg = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if !session.is_empty() {
            if let Some(conv) = engine.conversation(&session) {
                for msg in conv.rows().iter().rev().take(40) {
                    if msg.role != "assistant" {
                        continue;
                    }
                    for cit in extract_citations(&msg.text) {
                        if seen.insert(cit.target.clone()) {
                            agg.push(cit);
                        }
                    }
                }
            }
        }
        let title = clarp_core::tr!("Conversation sources ({})", agg.len());
        apply_sources_model(&bridge, &title, &agg);
    }
}

