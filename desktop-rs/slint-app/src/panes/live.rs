//! Live ticking, picture decode refreshes, and workspace pane tree synchronization.

use clarp_engine::Change;
use slint::{ComponentHandle, Model, VecModel};

use crate::{App, AppWindow, PaneView, SplitView, WorkspaceTab};

use super::*;

impl App {
    pub fn tick_live(&self) {
        let mut running = false;
        let mut motion_changed = false;
        let mut stop_key_cache: Option<String> = None;
        let mut panes = self.pane_state.borrow_mut();
        for index in 0..panes.len() {
            let pane = &mut panes[index];
            if !pane.view.shown {
                pane.dirty_messages = true;
                continue;
            }
            let session = pane.session.clone();
            let engine = self.engine.borrow();
            let pane_ticking = crate::live_view::ticking(&engine, &session);
            running |= pane_ticking;
            if !pane_ticking
                && pane.view.live_status.is_empty()
                && !pane.view.live_busy
                && engine.live_view(&session).is_none()
            {
                continue;
            }
            let stop_ref = if engine.live_active(&session) {
                Some(stop_key_cache.get_or_insert_with(|| crate::live_view::stop_key(&engine)).as_str())
            } else {
                None
            };
            let (status, busy, key) = crate::live_view::status_with_stop_key(&engine, &session, stop_ref);
            let rows = engine.conversation(&session).map_or(&[][..], |c| c.rows());
            if let Some(live) = crate::live_view::present(&engine, &session, rows, &self.expanded.borrow()) {
                // A durable row in an entry's place is the chat's, not the clock's.
                for entry in live.entries.iter().filter(|e| e.row.is_empty()) {
                    // Live entries reside at the tail of `pane.shown`; scanning in reverse
                    // avoids O(N) head-to-tail scans across 1,000-row transcripts on every tick.
                    let Some(at) = pane.shown.iter().rposition(|s| s.3 == entry.key) else { continue };
                    let Some(prev_row) = pane.messages.row_data(at) else { continue };
                    // A row keeps its band of a work box (#727) as it ticks.
                    let edge = prev_row.work_box.clone();
                    let signature = boxed_signature(&crate::live_view::signature(entry), &edge);
                    if pane.shown[at].2 == signature {
                        continue;
                    }
                    pane.shown[at].2 = signature;
                    // A running time ticking is not news.
                    if at + 1 == pane.shown.len() {
                        pane.tail = Some((entry.key.clone(), pane.shown[at].2.clone()));
                    }
                    let prev_shimmer = !prev_row.live.shimmer.is_empty();
                    let mut row = pane.rows.live_row(entry);
                    let next_shimmer = !row.live.shimmer.is_empty();
                    row.work_box = edge;
                    let nested_changed = crate::view::reuse_message_row_models(&prev_row, &mut row);
                    let same_height = !nested_changed && same_height_live_tick(&prev_row, &row);
                    let book_kept = same_height && pane.book.refresh_row_same_height(&row);
                    pane.messages.set_row_data(at, row);
                    let had_shimmer = pane.has_shimmer;
                    if next_shimmer {
                        pane.has_shimmer = true;
                    } else if prev_shimmer {
                        pane.has_shimmer = (0..pane.messages.row_count()).any(|i| pane.messages.row_data(i).is_some_and(|r| !r.live.shimmer.is_empty()));
                    }
                    if pane.has_shimmer != had_shimmer {
                        motion_changed = true;
                    }
                    crate::scroll_journal::event(&pane.id, "live");
                    if !book_kept {
                        pane.book.mark_rows_changed();
                        crate::scroll_book::measure_soon();
                    }
                }
            }
            drop(engine);
            if pane.view.live_status != status.as_str() || pane.view.live_busy != busy {
                motion_changed |= pane.view.live_busy != busy;
                pane.view.live_status = status.into();
                pane.view.live_busy = busy;
                pane.view.live_stop_key = key.into();
                let view = self.pane_view(pane);
                pane.view = view.clone();
                self.panes.set_row_data(index, view);
            }
        }
        drop(panes);
        crate::playback::refresh_overlays(self);
        crate::live_view::keep_ticking(running);
        if motion_changed {
            crate::motion::sync_now();
        }
    }

    /// Patches matching `MessageImage` entries in place across visible panes
    /// (and the open lightbox, if any) when an off-thread picture decode lands,
    /// avoiding a full sidebar rebuild and transcript re-presentation.
    pub fn refresh_picture_panes(&self, host: &str, path: &str, image: Option<slint::Image>, failed: bool) {
        let mut panes = self.pane_state.borrow_mut();
        for pane in panes.iter_mut() {
            if !pane.view.shown {
                if pane.has_images {
                    pane.dirty_messages = true;
                }
                continue;
            }
            if !pane.has_images {
                continue;
            }
            let pane_host = self.engine.borrow().transcript_image_host(&pane.session).map(str::to_owned);
            if pane_host.as_deref() != Some(host) {
                continue;
            }
            for row_idx in 0..pane.messages.row_count() {
                if let Some(shown) = pane.shown.get(row_idx)
                    && !shown.0.body.contains("![")
                    && !shown.0.message.text.contains("![")
                {
                    continue;
                }
                let Some(row) = pane.messages.row_data(row_idx) else { continue };
                for block_idx in 0..row.blocks.row_count() {
                    let Some(block) = row.blocks.row_data(block_idx) else { continue };
                    if block.kind != "images" {
                        continue;
                    }
                    let Some(images_model) = block.images.as_any().downcast_ref::<VecModel<crate::MessageImage>>() else {
                        continue;
                    };
                    for img_idx in 0..images_model.row_count() {
                        let Some(mut item) = images_model.row_data(img_idx) else { continue };
                        if !crate::artifacts_view::matches_media_path(&item.url, host, path) {
                            continue;
                        }
                        if let Some(pic) = &image {
                            item.image = pic.clone();
                            item.loaded = true;
                            item.failed = false;
                        } else if failed {
                            item.failed = true;
                        }
                        images_model.set_row_data(img_idx, item);
                    }
                }
            }
        }
        drop(panes);
        if let Some(window) = self.window.upgrade()
            && window.get_overlay() == "image"
        {
            let image_view_images = window.global::<crate::ReportBridge>().get_image_view_images();
            if let Some(images_model) = image_view_images
                .as_any()
                .downcast_ref::<VecModel<crate::MessageImage>>()
            {
                for img_idx in 0..images_model.row_count() {
                    let Some(mut item) = images_model.row_data(img_idx) else { continue };
                    if !crate::artifacts_view::matches_media_path(&item.url, host, path) {
                        continue;
                    }
                    if let Some(pic) = &image {
                        item.image = pic.clone();
                        item.loaded = true;
                        item.failed = false;
                    } else if failed {
                        item.failed = true;
                    }
                    images_model.set_row_data(img_idx, item);
                }
            }
        }
    }

    /// Brings the panes up to date with the engine after `changes`.
    pub fn refresh_panes(&self, window: &AppWindow, changes: &[Change]) {
        let layout_changed = changes.iter().any(|c| matches!(c, Change::Panes | Change::Selection));
        let mut rebound = Vec::new();
        if layout_changed || self.pane_state.borrow().is_empty() {
            let (layout, active) = {
                let engine = self.engine.borrow();
                (engine.panes().view_layout(), engine.panes().active_pane_id().to_owned())
            };
            let mut old = std::mem::take(&mut *self.pane_state.borrow_mut());
            let mut next = Vec::new();
            for row in &layout {
                let id = text(row, "id");
                let mut pane = match old.iter().position(|p| p.id == id) {
                    Some(index) => old.remove(index),
                    None => PaneState::new(&id),
                };
                let session = text(row, "session");
                if pane.session != session {
                    // Another chat: stash the previous chat's parsed rows and
                    // measured heights so switching back is instant, then
                    // restore any cached state for the newly selected session.
                    let previous = std::mem::replace(&mut pane.session, session.clone());
                    let prev_count = pane.messages.row_count();
                    crate::scroll_journal::reset(&pane.id, "chat", prev_count);
                    if !previous.is_empty() && prev_count > 0 {
                        let stashed = StashedChat {
                            rows: std::mem::take(&mut pane.rows),
                            heights: pane.book.take_saved(),
                        };
                        self.chat_stash.borrow_mut().insert(previous, stashed);
                    } else {
                        pane.rows.clear();
                        pane.book.clear();
                    }
                    if let Some(restored) = self.chat_stash.borrow_mut().remove(&session) {
                        pane.rows = restored.rows;
                        pane.book.restore_saved(restored.heights);
                    }
                    pane.shown.clear();
                    pane.tail = None;
                    pane.view.news = false;
                    pane.presented_with = None;
                    pane.cards.clear();
                    pane.slots.clear();
                    pane.messages.set_vec(Vec::new());
                    pane.has_shimmer = false;
                    pane.has_clock_artifact = false;
                    pane.has_images = false;
                    pane.dirty_messages = false;
                    pane.dirty_chrome = false;
                    pane.last_live_shape = None;
                    pane.had_live_error = false;
                    pane.draft = self.engine.borrow().draft(&session);
                    pane.draft_set += 1;
                    pane.draft_cursor = 0;
                    pane.mention = None;
                    pane.mention_dismissed = None;
                    pane.to_latest += 1;
                    rebound.push(id.clone());
                }
                let view = &mut pane.view;
                view.session = session.into();
                view.x = number(row, "x");
                view.y = number(row, "y");
                view.width = number(row, "width");
                view.height = number(row, "height");
                view.shown = row.get("shown").and_then(serde_json::Value::as_bool).unwrap_or(false);
                view.active = id == active;
                next.push(pane);
            }
            *self.pane_state.borrow_mut() = next;
            let engine = self.engine.borrow();
            let splits: Vec<SplitView> = engine
                .panes()
                .split_layout()
                .iter()
                .map(|s| SplitView {
                    id: text(s, "id").into(),
                    vertical: text(s, "direction") == "vertical",
                    x: number(s, "x"),
                    y: number(s, "y"),
                    width: number(s, "width"),
                    height: number(s, "height"),
                    ratio: number(s, "ratio"),
                })
                .collect();
            crate::model_sync::sync_model_rc(&window.get_splits(), splits, |m| window.set_splits(m));
            let active_workspace = engine.panes().active_workspace().to_owned();
            let tabs: Vec<WorkspaceTab> = engine
                .panes()
                .workspaces()
                .iter()
                .map(|w| WorkspaceTab { id: text(w, "id").into(), name: text(w, "name").into(), active: text(w, "id") == active_workspace })
                .collect();
            let workspace_bar = self.prefs.borrow().workspace_bar;
            if window.get_workspace_bar() != workspace_bar {
                window.set_workspace_bar(workspace_bar);
            }
            crate::model_sync::sync_model_rc(&window.get_workspaces(), tabs, |m| window.set_workspaces(m));
            let warning = engine.panes().workspace_save_warning();
            if window.get_save_warning() != warning {
                window.set_save_warning(warning.into());
            }
        }
        // Only cross-pane data mutations rebuild every pane's header/composer;
        // pure pane focus or selection switches only rebuild panes whose
        // session actually changed (`fresh`) or had deferred chrome updates.
        let everything = changes.iter().any(|c| matches!(c, Change::Preferences | Change::Roster | Change::Profile | Change::ServerInfo | Change::LoadedSkills));
        let mut panes = std::mem::take(&mut *self.pane_state.borrow_mut());
        for pane in &mut panes {
            let session = pane.session.clone();
            if clarp_core::panes::is_artifact_session(&session) {
                pane.view = self.pane_view(pane);
                continue;
            }
            let presentation = self.presentation_key(&session);
            let fresh = rebound.contains(&pane.id);
            // A preference re-presents a transcript only when one its rows
            // depend on changed (the theme, voice and the rest do not).
            // The roster brings the Host's chat view (#702).
            let preference = changes.iter().any(|c| matches!(c, Change::Preferences | Change::Roster)) && pane.presented_with != Some(presentation);
            let full_conv = fresh
                || preference
                || pane.dirty_messages
                || changes.iter().any(|c| matches!(c, Change::Narrator | Change::Updates) || matches!(c, Change::Conversation(s) if *s == session));
            let live_only = !full_conv && changes.iter().any(|c| matches!(c, Change::Live(s) if *s == session));
            let composer = fresh
                || everything
                || pane.dirty_chrome
                || changes.iter().any(|c| matches!(c, Change::Composer(s) | Change::Live(s) | Change::Stopped(s) | Change::Queue(s) if *s == session))
                || (!pane.view.stop_notice.is_empty() && changes.iter().any(|c| matches!(c, Change::Conversation(s) if *s == session)));
            let avatar_only = !(composer || everything) && changes.iter().any(|c| matches!(c, Change::Avatars));
            // Hidden workspace tab panes defer work until the user switches back
            // to their workspace tab (`pane.view.shown` becomes true).
            if !pane.view.shown {
                if full_conv || live_only {
                    pane.dirty_messages = true;
                }
                if composer || everything || avatar_only || changes.contains(&Change::HostDown) {
                    pane.dirty_chrome = true;
                }
                pane.view = self.pane_view(pane);
                continue;
            }
            if full_conv || (live_only && !self.try_fast_live_update(pane)) {
                self.messages(pane);
                let engine = self.engine.borrow();
                let chat = engine.conversation(&session);
                pane.view.loading_messages = chat.is_some_and(|c| c.loading());
                pane.view.messages_failed = chat.is_some_and(|c| !c.loading() && !c.error().is_empty());
            }
            // A portrait made since: the header's avatar takes it.
            if avatar_only {
                pane.view.portrait = self.header_portrait(&session);
            }
            if composer || everything {
                pane.dirty_chrome = false;
                let engine = self.engine.borrow();
                let mut view = pane.view.clone();
                self.header(&engine, &mut view, &session);
                Self::composer(&engine, &mut view, &session);
                drop(engine);
                view.portrait = self.header_portrait(&session);
                pane.view = view;
            }
            if composer || everything || changes.contains(&Change::HostDown) { crate::host_down_view::pane(&self.engine.borrow(), &mut pane.view, &session); }
            pane.view = self.pane_view(pane);
        }
        let running = panes.iter().any(|p| p.view.shown && crate::live_view::ticking(&self.engine.borrow(), &p.session));
        crate::live_view::keep_ticking(running);
        let views: Vec<PaneView> = panes.iter().map(|p| p.view.clone()).collect();
        *self.pane_state.borrow_mut() = panes;
        // Remove closed panes, update kept panes in place by id (so moving or
        // swapping panes keeps their Slint elements, scroll, and focus intact),
        // and append newly opened panes.
        let mut index = 0;
        while index < self.panes.row_count() {
            let id = self.panes.row_data(index).map(|v| v.id.clone()).unwrap_or_default();
            if views.iter().any(|v| v.id == id) {
                index += 1;
            } else {
                self.panes.remove(index);
            }
        }
        for view in views {
            if let Some(pos) = (0..self.panes.row_count())
                .find(|&i| self.panes.row_data(i).is_some_and(|c| c.id == view.id))
            {
                if self.panes.row_data(pos).as_ref() != Some(&view) {
                    self.panes.set_row_data(pos, view);
                }
            } else {
                self.panes.push(view);
            }
        }
        if let Some(window) = crate::window() && crate::artifact_panel::is_open(&window) {
            crate::artifact_panel::sync_aux_tabs(self, &window);
            if layout_changed {
                crate::artifact_panel::sync_webview(self, &window);
            }
        }
    }
}
