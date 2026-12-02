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

/// Logical pixel rectangle of the side panel's preview body in window
/// coordinates.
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

pub const UNAVAILABLE_HINT: &str = "Embedded preview unavailable on this display backend — open in browser";

#[cfg(feature = "embedded-webview")]
mod imp {
    use super::*;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use slint::winit_030::WinitWindowAccessor;
    use wry::dpi::{LogicalPosition, LogicalSize};
    use wry::{Rect, WebView, WebViewBuilder};

    struct LiveWebView {
        webview: WebView,
        url: String,
        bounds: PreviewBounds,
        visible: bool,
        #[cfg(target_os = "linux")]
        gtk_pump: Option<slint::Timer>,
    }

    thread_local! {
        static LIVE: RefCell<Option<LiveWebView>> = const { RefCell::new(None) };
        #[cfg(target_os = "linux")]
        static GTK_READY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    fn to_rect(bounds: PreviewBounds) -> Rect {
        Rect {
            position: LogicalPosition::new(bounds.x.max(0.0), bounds.y.max(0.0)).into(),
            size: LogicalSize::new(bounds.width.max(1.0), bounds.height.max(1.0)).into(),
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

    pub fn is_alive() -> bool {
        LIVE.with(|l| l.borrow().is_some())
    }

    pub fn teardown() {
        LIVE.with(|l| {
            if let Some(live) = l.borrow_mut().take() {
                let _ = live.webview.set_visible(false);
                drop(live);
                #[cfg(target_os = "linux")]
                flush_gtk();
            }
        });
    }

    pub fn set_bounds(bounds: PreviewBounds) {
        if !bounds.is_usable() {
            return;
        }
        LIVE.with(|l| {
            if let Some(live) = l.borrow_mut().as_mut() {
                if bounds.differs_from(live.bounds) {
                    if let Err(error) = live.webview.set_bounds(to_rect(bounds)) {
                        eprintln!("clarp-slint: webview set_bounds failed: {error}");
                    } else {
                        live.bounds = bounds;
                    }
                }
            }
        });
    }

    pub fn sync(
        window: &AppWindow,
        should_exist: bool,
        visible: bool,
        url: &str,
        bounds: PreviewBounds,
    ) -> MountOutcome {
        if !should_exist || url.is_empty() {
            teardown();
            return MountOutcome::TornDown;
        }

        // Hide without spawning when on Source tab, covered by an overlay,
        // or before the panel has measurable geometry.
        if !visible || !bounds.is_usable() {
            LIVE.with(|l| {
                if let Some(live) = l.borrow_mut().as_mut() {
                    if live.visible {
                        let _ = live.webview.set_visible(false);
                        live.visible = false;
                        #[cfg(target_os = "linux")]
                        {
                            flush_gtk();
                            live.gtk_pump = None;
                        }
                    }
                }
            });
            return MountOutcome::Hidden;
        }

        // Update existing live WebView in place.
        let updated = LIVE.with(|l| {
            let mut slot = l.borrow_mut();
            let Some(live) = slot.as_mut() else {
                return false;
            };
            if live.url != url {
                if let Err(error) = live.webview.load_url(url) {
                    eprintln!("clarp-slint: webview load_url failed: {error}");
                } else {
                    live.url = url.to_owned();
                }
            }
            if bounds.differs_from(live.bounds) {
                if let Err(error) = live.webview.set_bounds(to_rect(bounds)) {
                    eprintln!("clarp-slint: webview set_bounds failed: {error}");
                } else {
                    live.bounds = bounds;
                }
            }
            if !live.visible {
                let _ = live.webview.set_visible(true);
                live.visible = true;
                #[cfg(target_os = "linux")]
                if live.gtk_pump.is_none() {
                    live.gtk_pump = Some(start_gtk_pump());
                }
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

        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            window.window().with_winit_window(|w| {
                WebViewBuilder::new()
                    .with_url(url)
                    .with_bounds(to_rect(bounds))
                    .with_visible(true)
                    .build_as_child(w)
            })
        }));

        match built {
            Ok(Some(Ok(webview))) => {
                #[cfg(target_os = "linux")]
                let gtk_pump = Some(start_gtk_pump());
                LIVE.with(|l| {
                    *l.borrow_mut() = Some(LiveWebView {
                        webview,
                        url: url.to_owned(),
                        bounds,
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

    pub fn teardown() {}

    pub fn set_bounds(_bounds: PreviewBounds) {}

    pub fn sync(
        _window: &AppWindow,
        should_exist: bool,
        visible: bool,
        url: &str,
        _bounds: PreviewBounds,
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

pub use imp::{is_alive, set_bounds, sync, teardown};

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
}
