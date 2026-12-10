//! Lazy embedded `wry` WebView mounted inside `ArtifactSidePanel`'s preview
//! body for HTML reports, interactive HTML forms, and SVGs.
//!
//! Strict zero-overhead lifecycle:
//! - Nothing (no GTK, no WebKit, no WebView2, no WKWebView) is initialized at
//!   app startup.
//! - A child WebView is created ONLY when the side panel is open on an HTML
//!   artifact, on the Preview tab, with `inpanelwebview` effectively enabled,
//!   and with no Slint overlay/dialog/command-palette covering it.
//! - Switching to the Source tab or opening an overlay immediately hides the
//!   WebView so native child surfaces never z-order over Slint overlays.
//! - Closing the panel, switching to a non-HTML artifact, or disabling
//!   `inpanelwebview` (e.g. switching to Keyboard focus mode under `auto`)
//!   drops the WebView completely, freeing its process memory and CPU.
//! - On headless/software backends or Wayland (where `wry::build_as_child` has
//!   no embeddable parent window handle), this module never panics and returns
//!   a clean fallback so the panel shows its summary and "Open in browser".

#[cfg(feature = "embedded-webview")]
use std::cell::RefCell;

#[cfg(feature = "embedded-webview")]
use slint::ComponentHandle;

use crate::AppWindow;

/// Logical pixel rectangle of the side panel's preview body in Slint window
/// coordinates (scaled by `window.window().scale_factor()`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PreviewBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[allow(dead_code)]
impl PreviewBounds {
    pub fn is_usable(self) -> bool {
        self.width >= 16.0 && self.height >= 16.0
    }

    fn differs_from(self, other: Self) -> bool {
        (self.x - other.x).abs() >= 1.0
            || (self.y - other.y).abs() >= 1.0
            || (self.width - other.width).abs() >= 1.0
            || (self.height - other.height).abs() >= 1.0
    }
}

/// Physical pixel rectangle inside the native host window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysicalBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl PhysicalBounds {
    pub fn is_usable(self) -> bool {
        self.width >= 16 && self.height >= 16
    }
}

/// Converts Slint logical preview bounds into exact physical pixels inside the
/// native host window, accounting for both monitor DPI and `uiScale` via
/// `scale_factor`, and clamping to the window's physical size so the child
/// surface never bleeds outside the window.
pub fn to_physical_bounds(
    bounds: PreviewBounds,
    scale_factor: f64,
    window_width: u32,
    window_height: u32,
) -> PhysicalBounds {
    if !bounds.is_usable() {
        return PhysicalBounds::default();
    }
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let mut x = (bounds.x.max(0.0) * scale).round() as i32;
    let mut y = (bounds.y.max(0.0) * scale).round() as i32;
    let mut width = (bounds.width.max(1.0) * scale).round().max(1.0) as u32;
    let mut height = (bounds.height.max(1.0) * scale).round().max(1.0) as u32;

    if window_width > 0 {
        let max_x = window_width.saturating_sub(1) as i32;
        x = x.clamp(0, max_x);
        let avail_w = window_width.saturating_sub(x as u32);
        width = width.min(avail_w);
    }
    if window_height > 0 {
        let max_y = window_height.saturating_sub(1) as i32;
        y = y.clamp(0, max_y);
        let avail_h = window_height.saturating_sub(y as u32);
        height = height.min(avail_h);
    }

    PhysicalBounds { x, y, width, height }
}

/// Result of reconciling the embedded WebView with the current panel state.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MountOutcome {
    /// Child WebView is live and visible over the preview body.
    Active,
    /// Panel is on Source tab, covered by an overlay, or still animating open.
    Hidden,
    /// WebView is not needed and has been completely dropped.
    TornDown,
    /// Display backend or build does not support embedded child WebViews.
    Fallback(&'static str),
}

pub const UNAVAILABLE_HINT: &str = "Embedded preview unavailable on this display backend: open in browser";

/// Clamps user artifact zoom to a sane range (`0.5`..=`3.0`).
pub fn clamp_zoom(zoom: f64) -> f64 {
    if zoom.is_finite() {
        zoom.clamp(0.5, 3.0)
    } else {
        1.0
    }
}

/// Computes the effective WebView zoom factor, compensating for XWayland
/// `force_zero_scaling` where GTK's integer scale (`gtk_scale = 1`) does not
/// reflect Slint's fractional monitor/UI scale (`slint_scale`).
pub fn effective_linux_zoom(user_zoom: f64, slint_scale: f64, gtk_scale: i32) -> f64 {
    let base = clamp_zoom(user_zoom);
    let ratio = if slint_scale.is_finite() && slint_scale > 0.0 {
        slint_scale / f64::from(gtk_scale.max(1))
    } else {
        1.0
    };
    (base * ratio).clamp(0.25, 6.0)
}

#[cfg(feature = "embedded-webview")]
mod imp {
    use super::*;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;
    use wry::dpi::{PhysicalPosition, PhysicalSize};
    use wry::{Rect, WebView, WebViewBuilder};

    struct LiveWebView {
        webview: WebView,
        url: String,
        allowed_url: std::sync::Arc<std::sync::Mutex<String>>,
        phys: PhysicalBounds,
        zoom: f64,
        visible: bool,
        #[cfg(target_os = "linux")]
        gtk_pump: Option<slint::Timer>,
    }

    thread_local! {
        static LIVE: RefCell<Option<LiveWebView>> = const { RefCell::new(None) };
        #[cfg(target_os = "linux")]
        static GTK_READY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn window_physical_bounds(window: &AppWindow, bounds: PreviewBounds) -> PhysicalBounds {
        let slint_win = window.window();
        let scale = f64::from(slint_win.scale_factor());
        let size = slint_win.size();
        to_physical_bounds(bounds, scale, size.width, size.height)
    }

    fn to_rect(phys: PhysicalBounds) -> Rect {
        Rect {
            position: PhysicalPosition::new(phys.x, phys.y).into(),
            size: PhysicalSize::new(phys.width.max(1), phys.height.max(1)).into(),
        }
    }

    /// True when the active Slint window exposes a native parent handle that
    /// `wry::WebViewBuilder::build_as_child` can embed into.
    pub fn is_supported(window: &AppWindow) -> bool {
        let raw = window
            .window()
            .with_winit_window(|w| w.window_handle().ok().map(|h| h.as_raw()))
            .flatten();
        match raw {
            #[cfg(target_os = "macos")]
            Some(RawWindowHandle::AppKit(_)) => true,
            #[cfg(target_os = "windows")]
            Some(RawWindowHandle::Win32(_)) => true,
            #[cfg(target_os = "linux")]
            Some(RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_)) => true,
            _ => false,
        }
    }

    #[cfg(target_os = "linux")]
    fn ensure_gtk() -> Result<(), String> {
        use gtk::prelude::ObjectExt;
        if GTK_READY.with(|g| g.get()) {
            return Ok(());
        }
        // WebKitGTK's DMABUF renderer inside a foreign X11 child window on
        // Wayland/XWayland compositors (such as Hyprland) can freeze its
        // viewport at the initial width and leave the rest of the ARGB child
        // window transparent. Disable DMABUF unless explicitly overridden.
        if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
            // SAFETY: called lazily on the main thread before WebKitGTK spawns
            // its web process.
            unsafe {
                std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
            }
        }
        // Restrict GTK to X11 before initialization so a Wayland environment
        // (`GDK_BACKEND=wayland,x11,*` + `WAYLAND_DISPLAY`) can never cause
        // GTK to open a Wayland display while winit holds an X11 window.
        gtk::gdk::set_allowed_backends("x11");
        gtk::init().map_err(|e| e.to_string())?;
        let display = gtk::gdk::Display::default()
            .ok_or_else(|| "GTK initialized without a default display".to_owned())?;
        let display_type = display.type_().name();
        if !display_type.contains("X11") {
            return Err(format!("GTK display backend is {display_type}, not X11"));
        }
        GTK_READY.with(|g| g.set(true));
        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn start_gtk_pump() -> slint::Timer {
        let timer = slint::Timer::default();
        timer.start(slint::TimerMode::Repeated, std::time::Duration::from_millis(16), || {
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
        });
        timer
    }

    #[cfg(target_os = "linux")]
    fn flush_gtk() {
        if GTK_READY.with(|g| g.get()) {
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
            if let Some(display) = gtk::gdk::Display::default() {
                display.flush();
            }
        }
    }

    /// Forces the foreign X11 container window and GTK widget hierarchy to an
    /// opaque background so an ARGB winit parent never shows desktop wallpaper
    /// through unpainted regions of the child window, and forwards bare Escape
    /// presses to close the side panel even when the webview holds focus.
    #[cfg(target_os = "linux")]
    fn configure_linux_surface(webview: &WebView) {
        use gtk::prelude::{BinExt, Cast, CssProviderExt, StyleContextExt, WidgetExt, WidgetExtManual};
        use wry::WebViewExtUnix;

        let wk = webview.webview();
        let provider = gtk::CssProvider::new();
        let _ = provider.load_from_data(b"window, box { background-color: #ffffff; background-image: none; }");
        if let Some(toplevel) = wk.toplevel().and_then(|w| w.downcast::<gtk::Window>().ok()) {
            toplevel.set_app_paintable(false);
            toplevel.style_context().add_provider(&provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
            if let Some(child) = toplevel.child() {
                child.style_context().add_provider(&provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
            }
        }
        wk.add_events(
            gtk::gdk::EventMask::SCROLL_MASK | gtk::gdk::EventMask::SMOOTH_SCROLL_MASK,
        );
        wk.connect_key_press_event(|_, event| {
            let state = event.state();
            let ctrl = state.contains(gtk::gdk::ModifierType::CONTROL_MASK);
            let other_mods = state.intersects(
                gtk::gdk::ModifierType::MOD1_MASK | gtk::gdk::ModifierType::SUPER_MASK,
            );
            if !ctrl && !other_mods && event.keyval() == gtk::gdk::keys::constants::Escape {
                let _ = slint::invoke_from_event_loop(|| {
                    if let (Some(app), Some(window)) = (crate::app(), crate::window())
                        && crate::artifact_panel::is_open(&window)
                    {
                        crate::artifact_panel::close(&app, &window);
                    }
                });
                return gtk::glib::Propagation::Stop;
            }
            if ctrl && !other_mods {
                let kv = event.keyval();
                let ch = kv.to_unicode();
                let action = if matches!(ch, Some('+') | Some('='))
                    || kv == gtk::gdk::keys::constants::KP_Add
                {
                    Some(1)
                } else if matches!(ch, Some('-') | Some('_'))
                    || kv == gtk::gdk::keys::constants::KP_Subtract
                {
                    Some(-1)
                } else if ch == Some('0') || kv == gtk::gdk::keys::constants::KP_0 {
                    Some(0)
                } else {
                    None
                };
                if let Some(dir) = action {
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(window) = crate::window() {
                            match dir {
                                1 => crate::artifact_panel::zoom_in(&window),
                                -1 => crate::artifact_panel::zoom_out(&window),
                                _ => crate::artifact_panel::zoom_reset(&window),
                            }
                        }
                    });
                    return gtk::glib::Propagation::Stop;
                }
            }
            gtk::glib::Propagation::Proceed
        });
        wk.connect_scroll_event(|_, event| {
            if !event.state().contains(gtk::gdk::ModifierType::CONTROL_MASK) {
                return gtk::glib::Propagation::Proceed;
            }
            let step = match event.direction() {
                gtk::gdk::ScrollDirection::Up => Some(1),
                gtk::gdk::ScrollDirection::Down => Some(-1),
                gtk::gdk::ScrollDirection::Smooth => {
                    let (_, dy) = event.delta();
                    if dy < -0.01 {
                        Some(1)
                    } else if dy > 0.01 {
                        Some(-1)
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some(delta) = step {
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(window) = crate::window() {
                        crate::artifact_panel::step_zoom(&window, delta);
                    }
                });
                return gtk::glib::Propagation::Stop;
            }
            gtk::glib::Propagation::Proceed
        });
    }

    #[cfg(target_os = "linux")]
    fn compute_zoom(window: &AppWindow, webview: &WebView, user_zoom: f64) -> f64 {
        use gtk::prelude::WidgetExt;
        use wry::WebViewExtUnix;
        let slint_scale = f64::from(window.window().scale_factor());
        let gtk_scale = webview.webview().scale_factor();
        effective_linux_zoom(user_zoom, slint_scale, gtk_scale)
    }

    #[cfg(not(target_os = "linux"))]
    fn compute_zoom(_window: &AppWindow, _webview: &WebView, user_zoom: f64) -> f64 {
        clamp_zoom(user_zoom)
    }

    fn apply_zoom(window: &AppWindow, webview: &WebView, user_zoom: f64) -> f64 {
        let target = compute_zoom(window, webview, user_zoom);
        if let Err(error) = webview.zoom(target) {
            eprintln!("clarp-slint: webview zoom failed: {error}");
        }
        #[cfg(target_os = "linux")]
        flush_gtk();
        target
    }

    /// Synchronizes the X11 child window, GTK toplevel, container box, and
    /// WebKitWebView to `phys` in one step. `wry`'s stock X11 `set_bounds`
    /// resizes the foreign `GdkWindow` without updating `GtkWindow`'s default
    /// size or `WebKitWebView`'s size request, allowing GTK to snap the webview
    /// back to its initial width inside a larger transparent X11 window.
    #[cfg(target_os = "linux")]
    fn apply_bounds(webview: &WebView, phys: PhysicalBounds) -> Result<(), String> {
        use gtk::prelude::{BinExt, Cast, GtkWindowExt, WidgetExt};
        use wry::WebViewExtUnix;

        let wk = webview.webview();
        let gtk_scale = i32::max(1, wk.scale_factor());
        let gx = phys.x / gtk_scale;
        let gy = phys.y / gtk_scale;
        let gw = ((phys.width as i32) / gtk_scale).max(1);
        let gh = ((phys.height as i32) / gtk_scale).max(1);

        wk.set_size_request(gw, gh);
        if let Some(toplevel) = wk.toplevel().and_then(|w| w.downcast::<gtk::Window>().ok()) {
            toplevel.set_default_size(gw, gh);
            toplevel.resize(gw, gh);
            if let Some(gdk_win) = toplevel.window() {
                gdk_win.move_resize(gx, gy, gw, gh);
            }
            let alloc = gtk::Allocation::new(0, 0, gw, gh);
            toplevel.size_allocate(&alloc);
            if let Some(child) = toplevel.child() {
                child.size_allocate(&alloc);
            }
            wk.size_allocate(&alloc);
            toplevel.queue_resize();
            toplevel.queue_draw();
        } else {
            webview.set_bounds(to_rect(phys)).map_err(|e| e.to_string())?;
        }
        flush_gtk();
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn apply_bounds(webview: &WebView, phys: PhysicalBounds) -> Result<(), String> {
        webview.set_bounds(to_rect(phys)).map_err(|e| e.to_string())
    }

    pub fn is_alive() -> bool {
        LIVE.with(|l| l.borrow().is_some())
    }

    /// Restores X11/native keyboard focus to the parent winit host window so
    /// an embedded child WebView (GTK/WebKitGTK on Linux X11/XWayland) never
    /// leaves the main Slint window unresponsive to keystrokes after clicking
    /// back into Slint or hiding/closing the WebView.
    pub fn reclaim_host_focus(window: &AppWindow) {
        #[cfg(target_os = "linux")]
        {
            flush_gtk();
        }
        window.window().with_winit_window(|w| {
            w.focus_window();
        });
    }

    pub fn teardown() {
        let was_alive = LIVE.with(|l| {
            if let Some(live) = l.borrow_mut().take() {
                let _ = live.webview.set_visible(false);
                drop(live);
                #[cfg(target_os = "linux")]
                flush_gtk();
                true
            } else {
                false
            }
        });
        if was_alive && let Some(window) = crate::window() {
            reclaim_host_focus(&window);
        }
    }

    pub fn set_bounds(window: &AppWindow, bounds: PreviewBounds) {
        let phys = window_physical_bounds(window, bounds);
        if !phys.is_usable() {
            return;
        }
        LIVE.with(|l| {
            if let Some(live) = l.borrow_mut().as_mut()
                && phys != live.phys
            {
                if let Err(error) = apply_bounds(&live.webview, phys) {
                    eprintln!("clarp-slint: webview set_bounds failed: {error}");
                } else {
                    live.phys = phys;
                }
            }
        });
    }

    pub fn set_zoom(window: &AppWindow, zoom: f64) {
        LIVE.with(|l| {
            if let Some(live) = l.borrow_mut().as_mut() {
                let applied = apply_zoom(window, &live.webview, zoom);
                live.zoom = applied;
            }
        });
    }

    pub fn sync(
        window: &AppWindow,
        should_exist: bool,
        visible: bool,
        url: &str,
        bounds: PreviewBounds,
        zoom: f64,
    ) -> MountOutcome {
        if !should_exist || url.is_empty() {
            teardown();
            return MountOutcome::TornDown;
        }

        let phys = window_physical_bounds(window, bounds);

        // Hide without spawning when on Source tab, covered by an overlay,
        // or before the panel has measurable geometry.
        if !visible || !phys.is_usable() {
            let became_hidden = LIVE.with(|l| {
                if let Some(live) = l.borrow_mut().as_mut()
                    && live.visible
                {
                    let _ = live.webview.set_visible(false);
                    live.visible = false;
                    #[cfg(target_os = "linux")]
                    {
                        flush_gtk();
                        live.gtk_pump = None;
                    }
                    return true;
                }
                false
            });
            if became_hidden {
                reclaim_host_focus(window);
            }
            return MountOutcome::Hidden;
        }

        // Update existing live WebView in place.
        let updated = LIVE.with(|l| {
            let mut slot = l.borrow_mut();
            let Some(live) = slot.as_mut() else {
                return false;
            };
            if live.url != url {
                if let Ok(mut guard) = live.allowed_url.lock() {
                    *guard = url.to_owned();
                }
                if let Err(error) = live.webview.load_url(url) {
                    eprintln!("clarp-slint: webview load_url failed: {error}");
                } else {
                    live.url = url.to_owned();
                }
            }
            let became_visible = !live.visible;
            if became_visible {
                let _ = live.webview.set_visible(true);
                live.visible = true;
                #[cfg(target_os = "linux")]
                if live.gtk_pump.is_none() {
                    live.gtk_pump = Some(start_gtk_pump());
                }
            }
            if phys != live.phys || became_visible {
                if let Err(error) = apply_bounds(&live.webview, phys) {
                    eprintln!("clarp-slint: webview set_bounds failed: {error}");
                } else {
                    live.phys = phys;
                }
            }
            let desired_zoom = compute_zoom(window, &live.webview, zoom);
            if (desired_zoom - live.zoom).abs() > 0.005 || became_visible {
                live.zoom = apply_zoom(window, &live.webview, zoom);
            }
            true
        });
        if updated {
            return MountOutcome::Active;
        }

        // Lazy spawn: only reached when visible, enabled, and supported.
        if !is_supported(window) {
            return MountOutcome::Fallback(UNAVAILABLE_HINT);
        }

        #[cfg(target_os = "linux")]
        if let Err(error) = ensure_gtk() {
            eprintln!("clarp-slint: GTK init failed for embedded webview: {error}");
            return MountOutcome::Fallback(UNAVAILABLE_HINT);
        }

        let allowed_url = std::sync::Arc::new(std::sync::Mutex::new(url.to_owned()));
        let nav_allowed = allowed_url.clone();
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            window.window().with_winit_window(|w| {
                WebViewBuilder::new()
                    .with_incognito(true)
                    .with_url(url)
                    .with_bounds(to_rect(phys))
                    .with_transparent(false)
                    .with_background_color((255, 255, 255, 255))
                    .with_focused(false)
                    .with_visible(true)
                    .with_navigation_handler(move |target| {
                        let current = nav_allowed
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        match clarp_core::links::classify_webview_navigation(&target, &current) {
                            clarp_core::links::WebViewNavigation::Allow => true,
                            clarp_core::links::WebViewNavigation::OpenExternal => {
                                let _ = slint::invoke_from_event_loop(move || {
                                    crate::view::open_link(&target);
                                });
                                false
                            }
                            clarp_core::links::WebViewNavigation::Deny => false,
                        }
                    })
                    .with_new_window_req_handler(|_url, _features| wry::NewWindowResponse::Deny)
                    .with_download_started_handler(|_url, _path| false)
                    .build_as_child(w)
            })
        }));

        match built {
            Ok(Some(Ok(webview))) => {
                #[cfg(target_os = "linux")]
                configure_linux_surface(&webview);
                let _ = apply_bounds(&webview, phys);
                let applied_zoom = apply_zoom(window, &webview, zoom);
                #[cfg(target_os = "linux")]
                let gtk_pump = Some(start_gtk_pump());
                LIVE.with(|l| {
                    *l.borrow_mut() = Some(LiveWebView {
                        webview,
                        url: url.to_owned(),
                        allowed_url,
                        phys,
                        zoom: applied_zoom,
                        visible: true,
                        #[cfg(target_os = "linux")]
                        gtk_pump,
                    });
                });
                MountOutcome::Active
            }
            Ok(Some(Err(error))) => {
                eprintln!("clarp-slint: embedded webview unavailable: {error}");
                MountOutcome::Fallback(UNAVAILABLE_HINT)
            }
            Ok(None) => MountOutcome::Fallback(UNAVAILABLE_HINT),
            Err(_) => {
                eprintln!("clarp-slint: embedded webview panicked while mounting; falling back to summary");
                MountOutcome::Fallback(UNAVAILABLE_HINT)
            }
        }
    }
}

#[cfg(not(feature = "embedded-webview"))]
mod imp {
    use super::*;

    pub fn is_alive() -> bool {
        false
    }

    pub fn reclaim_host_focus(_window: &AppWindow) {}

    pub fn teardown() {}

    pub fn set_bounds(_window: &AppWindow, _bounds: PreviewBounds) {}

    pub fn set_zoom(_window: &AppWindow, _zoom: f64) {}

    pub fn sync(
        _window: &AppWindow,
        should_exist: bool,
        visible: bool,
        url: &str,
        _bounds: PreviewBounds,
        _zoom: f64,
    ) -> MountOutcome {
        if !should_exist || url.is_empty() {
            MountOutcome::TornDown
        } else if !visible {
            MountOutcome::Hidden
        } else {
            MountOutcome::Fallback(UNAVAILABLE_HINT)
        }
    }
}

pub use imp::{is_alive, reclaim_host_focus, set_bounds, set_zoom, sync, teardown};

/// Pure decision helper for whether an overlay/surface is covering the side
/// panel and must hide any native child WebView.
pub fn is_covered(
    overlay: &str,
    switcher_open: bool,
    surface: &str,
    video_fullscreen: bool,
    link_hints_active: bool,
) -> bool {
    let blocking_overlay = !overlay.is_empty() && overlay != "report";
    blocking_overlay || switcher_open || surface == "settings" || video_fullscreen || link_hints_active
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_bounds_usability_and_diff() {
        assert!(!PreviewBounds::default().is_usable());
        assert!(!PreviewBounds { x: 0.0, y: 0.0, width: 10.0, height: 100.0 }.is_usable());
        let a = PreviewBounds { x: 600.0, y: 72.0, width: 480.0, height: 700.0 };
        let b = PreviewBounds { x: 600.4, y: 72.2, width: 480.0, height: 700.0 };
        let c = PreviewBounds { x: 610.0, y: 72.0, width: 470.0, height: 700.0 };
        assert!(a.is_usable());
        assert!(!a.differs_from(b));
        assert!(a.differs_from(c));
    }

    #[test]
    fn physical_bounds_scales_logical_coords_by_ui_and_dpi_scale() {
        // 1440x900 window at default uiScale = 1.15 -> logical 1252.17 x 782.61
        let docked = PreviewBounds { x: 776.0, y: 87.0, width: 476.0, height: 696.0 };
        let phys = to_physical_bounds(docked, 1.15, 1440, 900);
        assert_eq!(phys, PhysicalBounds { x: 892, y: 100, width: 547, height: 800 });

        // Fullscreen at uiScale = 1.15 fills the exact physical width and clamps height cleanly.
        let full = PreviewBounds { x: 0.0, y: 87.0, width: 1252.2, height: 695.7 };
        let phys_full = to_physical_bounds(full, 1.15, 1440, 900);
        assert_eq!(phys_full, PhysicalBounds { x: 0, y: 100, width: 1440, height: 800 });

        // HiDPI 1.5x monitor * 1.15 uiScale = 1.725 on 1920x1200.
        let hidpi = PreviewBounds { x: 0.0, y: 80.0, width: 1113.04, height: 615.65 };
        let phys_hidpi = to_physical_bounds(hidpi, 1.725, 1920, 1200);
        assert_eq!(phys_hidpi, PhysicalBounds { x: 0, y: 138, width: 1920, height: 1062 });
    }

    #[test]
    fn physical_bounds_rejects_unusable_and_clamps_overflow() {
        assert_eq!(to_physical_bounds(PreviewBounds::default(), 1.15, 1440, 900), PhysicalBounds::default());
        let overflow = PreviewBounds { x: 1000.0, y: 700.0, width: 800.0, height: 500.0 };
        let phys = to_physical_bounds(overflow, 1.15, 1440, 900);
        assert_eq!(phys.x, 1150);
        assert_eq!(phys.y, 805);
        assert_eq!(phys.x as u32 + phys.width, 1440);
        assert_eq!(phys.y as u32 + phys.height, 900);
    }

    #[test]
    fn overlay_coverage_rules_hide_native_webview() {
        assert!(!is_covered("", false, "chats", false, false));
        assert!(!is_covered("report", false, "chats", false, false));
        assert!(is_covered("help", false, "chats", false, false));
        assert!(is_covered("connection", false, "chats", false, false));
        assert!(is_covered("", true, "chats", false, false));
        assert!(is_covered("", false, "settings", false, false));
        assert!(is_covered("", false, "chats", true, false));
        assert!(is_covered("", false, "chats", false, true));
    }

    #[test]
    fn zoom_clamping_and_linux_hidpi_ratio() {
        assert_eq!(clamp_zoom(0.1), 0.5);
        assert_eq!(clamp_zoom(5.0), 3.0);
        assert_eq!(clamp_zoom(f64::NAN), 1.0);
        assert!((effective_linux_zoom(1.0, 1.0, 1) - 1.0).abs() < 1e-6);
        assert!((effective_linux_zoom(1.2, 1.0, 1) - 1.2).abs() < 1e-6);
        assert!((effective_linux_zoom(1.0, 1.5, 1) - 1.5).abs() < 1e-6);
        assert!((effective_linux_zoom(1.2, 1.5, 1) - 1.8).abs() < 1e-6);
    }
}
