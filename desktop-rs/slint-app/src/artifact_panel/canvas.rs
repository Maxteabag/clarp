//! Living Canvas editing, revision history, unified diff, steering, and export actions.

use std::path::PathBuf;
use std::rc::Rc;

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{
    App, AppWindow, ArtifactPanelBridge, PanelDiffLine, PanelVersionItem,
};

use super::pdf::sanitize_path_part;
use super::*;

pub(super) fn clear_canvas_versions(bridge: &ArtifactPanelBridge<'_>) {
    crate::model_sync::clear_model_rc(&bridge.get_versions(), |m| bridge.set_versions(m));
    crate::model_sync::clear_model_rc(&bridge.get_version_diff_lines(), |m| {
        bridge.set_version_diff_lines(m)
    });
    if bridge.get_version_count() != 0 {
        bridge.set_version_count(0);
    }
    if bridge.get_active_version_index() != 0 {
        bridge.set_active_version_index(0);
    }
    if !bridge.get_version_label().is_empty() {
        bridge.set_version_label(SharedString::new());
    }
    if !bridge.get_version_diff_stats().is_empty() {
        bridge.set_version_diff_stats(SharedString::new());
    }
}

pub(super) fn init_canvas_content(bridge: &ArtifactPanelBridge<'_>, canvas_key: &str, text: &str) {
    let editable = !text.is_empty();
    bridge.set_editable(editable);
    bridge.set_editing(false);
    bridge.set_dirty(false);
    bridge.set_edit_text(text.into());
    bridge.set_cursor_offset(0);
    CURRENT_CANVAS_KEY.with(|k| *k.borrow_mut() = canvas_key.to_owned());
    CURRENT_CLEAN_TEXT.with(|t| *t.borrow_mut() = text.to_owned());
    CURRENT_DRAFT_TEXT.with(|t| *t.borrow_mut() = text.to_owned());

    if !editable {
        clear_canvas_versions(bridge);
        return;
    }

    let stamp = chrono::Local::now().format("%H:%M").to_string();
    let active_idx = CANVAS_REVISIONS.with(|map| {
        let mut map = map.borrow_mut();
        // Bound map size so long sessions never accumulate unbounded snapshots.
        if map.len() > 64 && !map.contains_key(canvas_key) {
            if let Some(oldest) = map.keys().next().cloned() {
                map.remove(&oldest);
            }
        }
        let history = map.entry(canvas_key.to_owned()).or_default();
        if history.is_empty() {
            history.push(CanvasRevision {
                version: 1,
                label: "v1".into(),
                summary: clarp_core::tr!("Original"),
                stamp,
                text: text.to_owned(),
            });
        } else if history.last().is_some_and(|last| last.text != text) {
            let next_num = history.len() as i32 + 1;
            history.push(CanvasRevision {
                version: next_num,
                label: format!("v{next_num}"),
                summary: clarp_core::tr!("Updated"),
                stamp,
                text: text.to_owned(),
            });
        }
        history.len().saturating_sub(1)
    });

    sync_version_bridge(bridge, canvas_key, active_idx, None);
}

fn sync_version_bridge(
    bridge: &ArtifactPanelBridge<'_>,
    canvas_key: &str,
    active_idx: usize,
    unsaved_draft: Option<&str>,
) {
    let history = CANVAS_REVISIONS.with(|m| m.borrow().get(canvas_key).cloned().unwrap_or_default());
    if history.is_empty() {
        clear_canvas_versions(bridge);
        return;
    }
    let idx = active_idx.min(history.len() - 1);
    let items: Vec<PanelVersionItem> = history
        .iter()
        .enumerate()
        .map(|(i, rev)| PanelVersionItem {
            index: i as i32,
            label: rev.label.clone().into(),
            summary: rev.summary.clone().into(),
            stamp: rev.stamp.clone().into(),
            active: i == idx,
        })
        .collect();
    let count = history.len() as i32;
    let label = if count > 1 {
        format!("{} / {}", history[idx].label, count)
    } else {
        history[idx].label.clone()
    };
    crate::model_sync::sync_model_rc(&bridge.get_versions(), items, |m| bridge.set_versions(m));
    bridge.set_version_count(count);
    bridge.set_active_version_index(idx as i32);
    bridge.set_version_label(label.into());

    // Diff either unsaved edits against the active revision, or the active revision against its predecessor.
    let (diff_lines, stats) = if let Some(draft) = unsaved_draft {
        let base = &history[idx];
        let (lines, add, del) = compute_unified_diff(&base.text, draft);
        let stats = if add == 0 && del == 0 {
            String::new()
        } else {
            format!("{} → Unsaved · +{add} −{del}", base.label)
        };
        (lines, stats)
    } else if idx > 0 {
        let prev = &history[idx - 1];
        let cur = &history[idx];
        let (lines, add, del) = compute_unified_diff(&prev.text, &cur.text);
        let stats = if add == 0 && del == 0 {
            format!("{} → {} · no changes", prev.label, cur.label)
        } else {
            format!("{} → {} · +{add} −{del}", prev.label, cur.label)
        };
        (lines, stats)
    } else {
        (Vec::new(), String::new())
    };
    let slint_lines: Vec<PanelDiffLine> = diff_lines
        .into_iter()
        .map(|l| PanelDiffLine {
            kind: l.kind.into(),
            line_no: l.line_no.into(),
            text: l.text.into(),
        })
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_version_diff_lines(), slint_lines, |m| {
        bridge.set_version_diff_lines(m)
    });
    bridge.set_version_diff_stats(stats.into());
}

pub(super) fn toggle_canvas_edit(app: &App, window: &AppWindow) {
    let bridge = window.global::<ArtifactPanelBridge>();
    if !bridge.get_editable() {
        return;
    }
    let next = !bridge.get_editing();
    bridge.set_editing(next);
    if next {
        bridge.set_tab("source".into());
    }
    sync_webview(app, window);
}

pub(super) fn on_canvas_edit_changed(window: &AppWindow, text: &str) {
    CURRENT_DRAFT_TEXT.with(|d| *d.borrow_mut() = text.to_owned());
    let clean = CURRENT_CLEAN_TEXT.with(|c| c.borrow().clone());
    let dirty = text != clean;
    let bridge = window.global::<ArtifactPanelBridge>();
    if bridge.get_dirty() != dirty {
        bridge.set_dirty(dirty);
    }
    let key = CURRENT_CANVAS_KEY.with(|k| k.borrow().clone());
    if !key.is_empty() {
        let idx = bridge.get_active_version_index().max(0) as usize;
        sync_version_bridge(&bridge, &key, idx, dirty.then_some(text));
    }
}

fn apply_canvas_text_to_view(bridge: &ArtifactPanelBridge<'_>, text: &str) {
    bridge.set_source_text(text.into());
    bridge.set_copy_text(text.into());
    bridge.set_edit_text(text.into());
    let mode = bridge.get_mode();
    if mode == "report" {
        let blocks: Vec<MessageBlock> = crate::view::coalesce_plain_prose(
            clarp_engine::blocks::blocks(text)
                .iter()
                .map(|b| crate::view::message_block(b, false))
                .collect(),
        );
        crate::model_sync::sync_model_rc(&bridge.get_blocks(), blocks, |m| bridge.set_blocks(m));
    } else if mode == "code" {
        let mut block = bridge.get_code_block();
        block.text = text.into();
        bridge.set_code_block(block);
    }
}

pub(super) fn save_canvas_edit(app: &App, window: &AppWindow) {
    let draft = CURRENT_DRAFT_TEXT.with(|d| d.borrow().clone());
    let key = CURRENT_CANVAS_KEY.with(|k| k.borrow().clone());
    if key.is_empty() {
        return;
    }
    let stamp = chrono::Local::now().format("%H:%M").to_string();
    let (new_idx, new_label) = CANVAS_REVISIONS.with(|map| {
        let mut map = map.borrow_mut();
        let history = map.entry(key.clone()).or_default();
        let next_num = history.len() as i32 + 1;
        let label = format!("v{next_num}");
        history.push(CanvasRevision {
            version: next_num,
            label: label.clone(),
            summary: clarp_core::tr!("Edited"),
            stamp,
            text: draft.clone(),
        });
        (history.len() - 1, label)
    });
    CURRENT_CLEAN_TEXT.with(|c| *c.borrow_mut() = draft.clone());
    CURRENT_MESSAGE.with(|m| {
        if let Some(ctx) = m.borrow_mut().as_mut() {
            ctx.markdown = draft.clone();
        }
    });
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_dirty(false);
    apply_canvas_text_to_view(&bridge, &draft);
    sync_version_bridge(&bridge, &key, new_idx, None);
    show_save_toast(window, &clarp_core::tr!("Saved {}", new_label));
    let _ = app;
}

pub(super) fn revert_canvas_edit(window: &AppWindow) {
    let clean = CURRENT_CLEAN_TEXT.with(|c| c.borrow().clone());
    CURRENT_DRAFT_TEXT.with(|d| *d.borrow_mut() = clean.clone());
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_dirty(false);
    bridge.set_edit_text(clean.into());
    let key = CURRENT_CANVAS_KEY.with(|k| k.borrow().clone());
    if !key.is_empty() {
        let idx = bridge.get_active_version_index().max(0) as usize;
        sync_version_bridge(&bridge, &key, idx, None);
    }
}

pub(super) fn select_canvas_version(window: &AppWindow, idx: i32) {
    let key = CURRENT_CANVAS_KEY.with(|k| k.borrow().clone());
    if key.is_empty() {
        return;
    }
    let target = CANVAS_REVISIONS.with(|m| {
        let map = m.borrow();
        let history = map.get(&key)?;
        let clamped = (idx.max(0) as usize).min(history.len().saturating_sub(1));
        Some((clamped, history[clamped].text.clone()))
    });
    let Some((clamped, text)) = target else { return };
    CURRENT_CLEAN_TEXT.with(|c| *c.borrow_mut() = text.clone());
    CURRENT_DRAFT_TEXT.with(|d| *d.borrow_mut() = text.clone());
    let bridge = window.global::<ArtifactPanelBridge>();
    bridge.set_dirty(false);
    apply_canvas_text_to_view(&bridge, &text);
    sync_version_bridge(&bridge, &key, clamped, None);
}

pub(super) fn step_canvas_version(window: &AppWindow, delta: i32) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let count = bridge.get_version_count();
    if count <= 1 {
        return;
    }
    let next = (bridge.get_active_version_index() + delta).clamp(0, count - 1);
    select_canvas_version(window, next);
}

/// Extracts the non-empty paragraph or bounded line slice around `byte_offset`
/// so highlight-to-rewrite steering quotes the exact passage the user is on.
pub fn excerpt_around_offset(source: &str, byte_offset: usize) -> String {
    if source.trim().is_empty() {
        return String::new();
    }
    let mut safe = byte_offset.min(source.len());
    while safe > 0 && !source.is_char_boundary(safe) {
        safe -= 1;
    }
    // Locate paragraph boundaries (`\n\n`) around the caret.
    let before = &source[..safe];
    let after = &source[safe..];
    let start = before.rfind("\n\n").map(|i| i + 2).unwrap_or(0);
    let end = after.find("\n\n").map(|i| safe + i).unwrap_or(source.len());
    let paragraph = source[start..end].trim();
    let chosen = if paragraph.is_empty() {
        source.trim()
    } else {
        paragraph
    };
    let lines: Vec<&str> = chosen.lines().take(12).collect();
    let joined = lines.join("\n");
    if joined.chars().count() > 420 {
        let mut out: String = joined.chars().take(417).collect();
        out.push_str("...");
        out
    } else {
        joined
    }
}

/// Formats a clean highlight-to-rewrite steering prompt anchoring the active
/// canvas title and optional quoted excerpt with the user's instruction.
pub fn format_steer_prompt(title: &str, excerpt: &str, instruction: &str) -> String {
    let title = title.trim();
    let excerpt = excerpt.trim();
    let instruction = instruction.trim();
    let mut parts = Vec::new();
    if !title.is_empty() {
        parts.push(format!("Regarding \"{title}\":"));
    }
    if !excerpt.is_empty() {
        let quoted: Vec<String> = excerpt.lines().map(|l| format!("> {l}")).collect();
        parts.push(quoted.join("\n"));
    }
    if !instruction.is_empty() {
        parts.push(instruction.to_owned());
    } else {
        parts.push("Please revise this section in place: ".to_owned());
    }
    parts.join("\n\n")
}

pub(super) fn steer_canvas(app: &Rc<App>, window: &AppWindow, instruction: &str, send_now: bool) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let title = bridge.get_title().to_string();
    let current_text = CURRENT_DRAFT_TEXT.with(|d| d.borrow().clone());
    let offset = bridge.get_cursor_offset().max(0) as usize;
    let excerpt = if offset > 0 || bridge.get_editing() || bridge.get_tab() == "source" {
        excerpt_around_offset(&current_text, offset)
    } else {
        String::new()
    };
    let prompt = format_steer_prompt(&title, &excerpt, instruction);
    bridge.set_steer_instruction(SharedString::new());

    if send_now && !instruction.trim().is_empty() {
        let session = app.active_session();
        if !session.is_empty() {
            app.engine.borrow_mut().send_to(&session, &prompt, true);
            crate::pump_now(app);
            show_save_toast(window, &clarp_core::tr!("Sent revision request"));
            return;
        }
    }
    let pane_id = app.active_id().to_string();
    if !pane_id.is_empty() {
        app.set_draft_at(&pane_id, &prompt, prompt.len());
        app.focus_composer();
        show_save_toast(window, &clarp_core::tr!("Added to composer"));
    }
}

fn export_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        let dl = PathBuf::from(&home).join("Downloads");
        if dl.is_dir() {
            return dl;
        }
        return PathBuf::from(home);
    }
    std::env::temp_dir()
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub(super) fn run_export_action(app: &Rc<App>, window: &AppWindow, action: &str) {
    let bridge = window.global::<ArtifactPanelBridge>();
    let title = bridge.get_title().to_string();
    let raw = {
        let draft = CURRENT_DRAFT_TEXT.with(|d| d.borrow().clone());
        if !draft.is_empty() {
            draft
        } else {
            bridge.get_copy_text().to_string()
        }
    };
    match action {
        "copy" => {
            if !raw.is_empty() {
                if let Err(err) = crate::platform::clipboard::copy(&raw) {
                    app.engine
                        .borrow_mut()
                        .report_error(&clarp_core::tr!("Could not copy: {}", err));
                } else {
                    show_save_toast(window, &clarp_core::tr!("Copied"));
                }
            }
        }
        "save-md" => {
            if raw.is_empty() {
                return;
            }
            let stem = sanitize_path_part(if title.is_empty() { "artifact" } else { &title });
            let filename = if stem.ends_with(".md") {
                stem
            } else {
                format!("{stem}.md")
            };
            let path = export_dir().join(&filename);
            match std::fs::write(&path, raw.as_bytes()) {
                Ok(()) => show_save_toast(window, &clarp_core::tr!("Saved {}", filename)),
                Err(err) => app.engine.borrow_mut().report_error(&format!("Export failed: {err}")),
            }
        }
        "save-html" => {
            if raw.is_empty() {
                return;
            }
            let stem = sanitize_path_part(if title.is_empty() { "artifact" } else { &title });
            let filename = if stem.ends_with(".html") {
                stem
            } else {
                format!("{stem}.html")
            };
            let html_doc = if raw.trim_start().starts_with("<!")
                || raw.trim_start().starts_with("<html")
            {
                raw
            } else {
                format!(
                    "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\"><title>{}</title>\
                     <style>body{{max-width:820px;margin:40px auto;padding:0 20px;font-family:system-ui,sans-serif;line-height:1.6;background:#131314;color:#e8eaed}}pre{{white-space:pre-wrap;font-family:ui-monospace,monospace;background:#1e1f20;padding:16px;border-radius:8px}}</style>\
                     </head><body><h1>{}</h1><pre>{}</pre></body></html>\n",
                    html_escape(&title),
                    html_escape(&title),
                    html_escape(&raw)
                )
            };
            let path = export_dir().join(&filename);
            match std::fs::write(&path, html_doc.as_bytes()) {
                Ok(()) => show_save_toast(window, &clarp_core::tr!("Saved {}", filename)),
                Err(err) => app.engine.borrow_mut().report_error(&format!("Export failed: {err}")),
            }
        }
        "browser" => window.global::<crate::ReportBridge>().invoke_open_browser(),
        "external" => open_current_external(app),
        "save-artifact" => save_current_message_as_artifact(app, window),
        "audio-overview" => {
            let label = if title.is_empty() { "this artifact" } else { &title };
            let prompt = format!(
                "Create a concise spoken Audio Overview summarizing \"{label}\". Highlight the key takeaways, decisions, and open questions in a clear conversational script, and generate an audio artifact if audio synthesis is available."
            );
            let session = app.active_session();
            if !session.is_empty() {
                app.engine.borrow_mut().send_to(&session, &prompt, true);
                crate::pump_now(app);
                show_save_toast(window, &clarp_core::tr!("Requested Audio Overview"));
            }
        }
        _ => {}
    }
}

/// Computes a clean unified line-level diff between `old` and `new`, returning
/// `(diff_lines, added_count, removed_count)`.
pub fn compute_unified_diff(old: &str, new: &str) -> (Vec<DiffLine>, usize, usize) {
    if old == new {
        return (Vec::new(), 0, 0);
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();

    // Fast path for very large texts: prefix/suffix trim + replacement block.
    if old_lines.len().saturating_mul(new_lines.len()) > 250_000 {
        let mut prefix = 0;
        while prefix < old_lines.len()
            && prefix < new_lines.len()
            && old_lines[prefix] == new_lines[prefix]
        {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < (old_lines.len() - prefix)
            && suffix < (new_lines.len() - prefix)
            && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let mut out = Vec::new();
        let del_end = old_lines.len() - suffix;
        let add_end = new_lines.len() - suffix;
        let adds = add_end - prefix;
        let dels = del_end - prefix;
        out.push(DiffLine {
            kind: "hunk",
            line_no: String::new(),
            text: format!("@@ -{},{} +{},{} @@", prefix + 1, dels, prefix + 1, adds),
        });
        for (i, line) in old_lines[prefix..del_end].iter().enumerate() {
            out.push(DiffLine {
                kind: "del",
                line_no: format!("{}", prefix + i + 1),
                text: format!("- {line}"),
            });
        }
        for (i, line) in new_lines[prefix..add_end].iter().enumerate() {
            out.push(DiffLine {
                kind: "add",
                line_no: format!("{}", prefix + i + 1),
                text: format!("+ {line}"),
            });
        }
        return (out, adds, dels);
    }

    let m = old_lines.len();
    let n = new_lines.len();
    let mut dp = vec![vec![0u32; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            dp[i][j] = if old_lines[i] == new_lines[j] {
                dp[i + 1][j + 1] + 1
            } else {
                dp[i + 1][j].max(dp[i][j + 1])
            };
        }
    }

    #[derive(Clone, Copy)]
    enum Op {
        Ctx(usize, usize),
        Del(usize),
        Add(usize),
    }

    let mut ops = Vec::with_capacity(m + n);
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        if old_lines[i] == new_lines[j] {
            ops.push(Op::Ctx(i, j));
            i += 1;
            j += 1;
        } else if dp[i + 1][j] >= dp[i][j + 1] {
            ops.push(Op::Del(i));
            i += 1;
        } else {
            ops.push(Op::Add(j));
            j += 1;
        }
    }
    while i < m {
        ops.push(Op::Del(i));
        i += 1;
    }
    while j < n {
        ops.push(Op::Add(j));
        j += 1;
    }

    let changed: Vec<bool> = ops.iter().map(|op| !matches!(op, Op::Ctx(_, _))).collect();
    let mut include = vec![false; ops.len()];
    const CONTEXT: usize = 2;
    for (idx, &is_chg) in changed.iter().enumerate() {
        if is_chg {
            let lo = idx.saturating_sub(CONTEXT);
            let hi = (idx + CONTEXT + 1).min(ops.len());
            for flag in &mut include[lo..hi] {
                *flag = true;
            }
        }
    }

    let mut out = Vec::new();
    let mut adds = 0usize;
    let mut dels = 0usize;
    let mut in_hunk = false;
    for (idx, op) in ops.iter().enumerate() {
        if !include[idx] {
            in_hunk = false;
            continue;
        }
        if !in_hunk {
            let (o_start, n_start) = match *op {
                Op::Ctx(oi, ni) => (oi + 1, ni + 1),
                Op::Del(oi) => (oi + 1, 1),
                Op::Add(ni) => (1, ni + 1),
            };
            out.push(DiffLine {
                kind: "hunk",
                line_no: String::new(),
                text: format!("@@ -{o_start} +{n_start} @@"),
            });
            in_hunk = true;
        }
        match *op {
            Op::Ctx(_, ni) => out.push(DiffLine {
                kind: "ctx",
                line_no: format!("{}", ni + 1),
                text: format!("  {}", new_lines[ni]),
            }),
            Op::Del(oi) => {
                dels += 1;
                out.push(DiffLine {
                    kind: "del",
                    line_no: format!("{}", oi + 1),
                    text: format!("- {}", old_lines[oi]),
                });
            }
            Op::Add(ni) => {
                adds += 1;
                out.push(DiffLine {
                    kind: "add",
                    line_no: format!("{}", ni + 1),
                    text: format!("+ {}", new_lines[ni]),
                });
            }
        }
    }
    (out, adds, dels)
}

// =============================================================================
// Inline Citations & Right-Panel Sources Drawer
// =============================================================================

