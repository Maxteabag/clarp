//! Zoom controls and pointer hit-testing for `ArtifactSidePanel`.

use clarp_presenter::artifact_panel::{normalize_zoom, step_zoom_value, zoom_label};
#[cfg(test)]
pub(super) use clarp_presenter::artifact_panel::{ZOOM_MAX, ZOOM_MIN};
use slint::ComponentHandle;

use crate::panel_webview;
use crate::{AppWindow, ArtifactPanelBridge};

use super::PANEL_BOUNDS;

pub fn set_zoom(window: &AppWindow, zoom: f32) {
    let next = normalize_zoom(zoom);
    let bridge = window.global::<ArtifactPanelBridge>();
    if (bridge.get_zoom() - next).abs() > 0.001 {
        bridge.set_zoom(next);
    }
    bridge.set_zoom_label(zoom_label(next).into());
    panel_webview::set_zoom(window, f64::from(next));
}

pub fn step_zoom(window: &AppWindow, delta: i32) {
    let bridge = window.global::<ArtifactPanelBridge>();
    set_zoom(window, step_zoom_value(bridge.get_zoom(), delta));
}

pub fn zoom_in(window: &AppWindow) {
    step_zoom(window, 1);
}

pub fn zoom_out(window: &AppWindow) {
    step_zoom(window, -1);
}

pub fn zoom_reset(window: &AppWindow) {
    set_zoom(window, 1.0);
}

/// True when physical pointer coordinates `(phys_x, phys_y)` fall inside the
/// open artifact pane/panel (wherever it is placed in the workspace split tree
/// or when expanded fullscreen).
pub fn pointer_in_panel(window: &AppWindow, phys_x: f64, phys_y: f64) -> bool {
    let bridge = window.global::<ArtifactPanelBridge>();
    if !bridge.get_open() || bridge.get_aux_tab() != "canvas" || bridge.get_mode() == "list" {
        return false;
    }
    if bridge.get_fullscreen() {
        return true;
    }
    if phys_x < 0.0 || phys_y < 0.0 {
        return false;
    }
    let scale = f64::from(window.window().scale_factor()).max(0.1);
    let lx = phys_x / scale;
    let ly = phys_y / scale;
    let rect = PANEL_BOUNDS.with(|b| b.get());
    if rect.is_usable() {
        return lx >= rect.x
            && lx <= rect.x + rect.width
            && ly >= rect.y
            && ly <= rect.y + rect.height;
    }
    let win_w = f64::from(window.window().size().width) / scale;
    let panel_w = f64::from(bridge.get_panel_width()).clamp(300.0, (win_w * 0.72).max(320.0));
    lx >= (win_w - panel_w).max(0.0)
}

/// True when global `Ctrl+=` / `Ctrl+-` / `Ctrl+0` shortcuts should zoom the
/// open artifact panel rather than the chat transcript.
pub fn should_handle_zoom(window: &AppWindow) -> bool {
    let bridge = window.global::<ArtifactPanelBridge>();
    if !bridge.get_open() || bridge.get_aux_tab() != "canvas" || bridge.get_mode() == "list" {
        return false;
    }
    if bridge.get_fullscreen() || window.get_artifact_panel_focused() {
        return true;
    }
    let (px, py) = crate::platform::desktop::last_pointer_pos();
    pointer_in_panel(window, px, py)
}

