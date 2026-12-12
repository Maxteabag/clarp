use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::time::Duration;

/// True on Linux when `main.rs` intentionally forced winit onto XWayland so
/// `wry`'s X11 child WebView can embed. Under mixed-DPI Wayland compositors
/// (e.g. Hyprland with `force_zero_scaling`), winit's X11 backend reads raw
/// XRandR EDID DPI from the primary monitor instead of the compositor's real
/// per-monitor scale, so we resolve the active monitor's scale via Hyprland IPC.
pub(super) static USING_XWAYLAND: AtomicBool = AtomicBool::new(false);

#[cfg_attr(not(all(target_os = "linux", feature = "embedded-webview")), allow(dead_code))]
pub fn mark_xwayland(active: bool) {
    USING_XWAYLAND.store(active, Ordering::Relaxed);
}

thread_local! {
    /// The interface scale the reader chose (Ctrl+= / Ctrl+- / Ctrl+0).
    static UI_SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    /// The monitor's own scale, as the window system last said.
    static MONITOR_SCALE: std::cell::Cell<f32> = const { std::cell::Cell::new(1.0) };
    /// Last physical pointer coordinates inside the window (for Ctrl+wheel & panel zoom routing).
    pub(super) static LAST_POINTER_POS: std::cell::Cell<(f64, f64)> = const { std::cell::Cell::new((-1.0, -1.0)) };
    /// Whether Ctrl (or Cmd on macOS) is currently held according to winit.
    pub(super) static CTRL_HELD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Last known physical cursor coordinates inside the desktop window.
pub fn last_pointer_pos() -> (f64, f64) {
    LAST_POINTER_POS.with(|p| p.get())
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_force_zero_scaling(opt: &serde_json::Value) -> bool {
    if let Some(b) = opt.get("bool").and_then(serde_json::Value::as_bool) {
        return b;
    }
    if let Some(i) = opt.get("int").and_then(serde_json::Value::as_i64) {
        return i != 0;
    }
    false
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn resolve_hyprland_xwayland_scale(
    pid: u32,
    force_zero_scaling: bool,
    clients: &serde_json::Value,
    monitors: &serde_json::Value,
) -> Option<f32> {
    let client = clients
        .as_array()
        .and_then(|arr| arr.iter().find(|c| c.get("pid").and_then(serde_json::Value::as_u64) == Some(u64::from(pid))));
    if let Some(c) = client {
        // Native Wayland windows already receive accurate wp_fractional_scale_v1
        // events directly from winit; never override them.
        if c.get("xwayland").and_then(serde_json::Value::as_bool) == Some(false) {
            return None;
        }
    }
    if !force_zero_scaling {
        // Compositor scales non-zero-scaling XWayland surfaces itself; keep app at 1.0
        // so content is never double-scaled.
        return Some(1.0);
    }
    let mon_arr = monitors.as_array()?;
    let target_mon_id = client.and_then(|c| c.get("monitor").and_then(serde_json::Value::as_i64));
    let monitor = match target_mon_id {
        Some(id) => mon_arr.iter().find(|m| m.get("id").and_then(serde_json::Value::as_i64) == Some(id)),
        None => mon_arr.iter().find(|m| m.get("focused").and_then(serde_json::Value::as_bool) == Some(true)),
    }
    .or_else(|| mon_arr.first())?;
    let scale = monitor.get("scale").and_then(serde_json::Value::as_f64)? as f32;
    if scale.is_finite() && scale > 0.0 {
        Some(scale)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
fn hyprland_ipc_json(sock_path: &std::path::Path, command: &str) -> Option<serde_json::Value> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(sock_path).ok()?;
    let timeout = Some(Duration::from_millis(50));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    stream.write_all(command.as_bytes()).ok()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

#[cfg(target_os = "linux")]
fn hyprland_xwayland_monitor_scale() -> Option<f32> {
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").ok().filter(|s| !s.is_empty())?;
    let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok().filter(|s| !s.is_empty())?;
    let sock = std::path::PathBuf::from(runtime_dir).join("hypr").join(sig).join(".socket.sock");
    let opt = hyprland_ipc_json(&sock, "j/getoption xwayland:force_zero_scaling")?;
    let force_zero = parse_force_zero_scaling(&opt);
    let clients = hyprland_ipc_json(&sock, "j/clients")?;
    let monitors = hyprland_ipc_json(&sock, "j/monitors")?;
    resolve_hyprland_xwayland_scale(std::process::id(), force_zero, &clients, &monitors)
}

#[cfg(not(target_os = "linux"))]
fn hyprland_xwayland_monitor_scale() -> Option<f32> {
    None
}

pub(super) fn effective_monitor_scale(winit_scale: f32) -> f32 {
    if USING_XWAYLAND.load(Ordering::Relaxed)
        && let Some(compositor_scale) = hyprland_xwayland_monitor_scale()
    {
        return compositor_scale;
    }
    winit_scale
}

/// Re-checks the active monitor's scale under Hyprland XWayland and rescales
/// the window only if the monitor scale actually changed (e.g. after moving
/// between a 1.5x laptop panel and a 1.0x external ultrawide).
pub fn sync_monitor_scale() {
    if !USING_XWAYLAND.load(Ordering::Relaxed) {
        return;
    }
    let Some(compositor_scale) = hyprland_xwayland_monitor_scale() else { return };
    let current = MONITOR_SCALE.with(|s| s.get());
    let desired_total = compositor_scale * UI_SCALE.with(|s| s.get());
    let window_scale = crate::window().map(|w| {
        use slint::ComponentHandle;
        w.window().scale_factor()
    });
    if (compositor_scale - current).abs() > 0.005
        || window_scale.is_some_and(|ws| (ws - desired_total).abs() > 0.005)
    {
        monitor_scale_changed(compositor_scale);
        if let (Some(app), Some(window)) = (crate::app(), crate::window()) {
            crate::artifact_panel::sync_webview(&app, &window);
        }
    }
}

/// Scales the whole interface by `scale` on top of the monitor's factor.
pub fn set_ui_scale(scale: f32) {
    UI_SCALE.with(|s| s.set(scale));
    apply_scale();
}

pub(super) fn apply_scale() {
    use slint::ComponentHandle;
    use slint::winit_030::WinitWindowAccessor;
    let Some(window) = crate::window() else { return };
    if let Some(monitor) = window.window().with_winit_window(|w| effective_monitor_scale(w.scale_factor() as f32)) {
        MONITOR_SCALE.with(|s| s.set(monitor));
    }
    let scale = MONITOR_SCALE.with(|s| s.get()) * UI_SCALE.with(|s| s.get());
    rescale(window.window(), scale);
    crate::avatar_view::remake();
    if let Some(app) = crate::app() {
        crate::artifact_panel::sync_webview(&app, &window);
    }
}

/// The window moved to a monitor of another scale (an external display
/// plugged in or out): the reader's scale stays on top of the new one.
pub(crate) fn monitor_scale_changed(monitor: f32) {
    use slint::ComponentHandle;
    MONITOR_SCALE.with(|s| s.set(monitor));
    if let Some(window) = crate::window() {
        rescale(window.window(), monitor * UI_SCALE.with(|s| s.get()));
        crate::avatar_view::remake();
    }
}

/// Draws the window at `scale` in the pixels it has. Slint's
/// ScaleFactorChanged alone keeps the logical size, so the content would
/// outgrow the software renderer's buffer, which is sized from the pixels,
/// and the next frame panics ("buffer ... is too small to handle a window
/// of size ..."): a 1100x700 window on a 2x display at the default 1.15
/// asks for 2530x1610 in 2200x1400. The logical size follows the pixels.
pub(crate) fn rescale(window: &slint::Window, scale: f32) {
    window.dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged { scale_factor: scale });
    // Before the window system's window exists there are no pixels yet:
    // its first resize sets the size then.
    let pixels = window.size();
    if pixels.width > 0 && pixels.height > 0 {
        window.dispatch_event(slint::platform::WindowEvent::Resized { size: pixels.to_logical(scale) });
    }
}

