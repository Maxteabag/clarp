use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::time::Duration;

use clarp_core::tr;

pub use clarp_presenter::quick_summon::{
    ActiveWindow, CliOptions, SingleInstanceCommand, WindowGeometry, decode_single_instance_args,
    decode_single_instance_wire, encode_single_instance_args, encode_single_instance_wire,
    format_prompt_with_context, parse_cli_args, parse_hyprland_activewindow,
    parse_macos_active_window,
};
use clarp_presenter::quick_summon::IPC_CONTEXT_PREFIX;

/// Prepares launch arguments before forwarding to an already-running instance:
/// if `--quick-summon` is present without pre-captured context, captures the
/// currently focused OS window right now before the running instance takes focus.
pub fn prepare_forward_args(arguments: &[String]) -> Vec<String> {
    let parsed = parse_cli_args(arguments);
    if !parsed.quick_summon || parsed.active_window.is_some() {
        return arguments.to_vec();
    }
    let mut forwarded = arguments.to_vec();
    if let Some(window) = capture_active_window()
        && let Ok(serialized) = serde_json::to_string(&window.to_json())
    {
        forwarded.push(format!("{IPC_CONTEXT_PREFIX}{serialized}"));
    }
    forwarded
}

/// Non-blocking query of the currently focused desktop window (graceful `None` fallback).
pub fn capture_active_window() -> Option<ActiveWindow> {
    capture_active_window_platform().filter(|w| !w.is_self_window())
}

#[cfg(target_os = "linux")]
fn hyprland_socket_path() -> Option<PathBuf> {
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .ok()
        .filter(|s| !s.is_empty())?;
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty())?;
    Some(PathBuf::from(runtime).join("hypr").join(sig).join(".socket.sock"))
}

#[cfg(target_os = "linux")]
fn hyprland_ipc_request(command: &str) -> Option<String> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let sock = hyprland_socket_path()?;
    let mut stream = UnixStream::connect(sock).ok()?;
    let timeout = Some(Duration::from_millis(60));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    stream.write_all(command.as_bytes()).ok()?;
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

#[cfg(target_os = "linux")]
fn capture_active_window_platform() -> Option<ActiveWindow> {
    let raw = hyprland_ipc_request("j/activewindow")?;
    parse_hyprland_activewindow(&raw)
}

#[cfg(target_os = "macos")]
fn capture_active_window_platform() -> Option<ActiveWindow> {
    // ui-text: allow (AppleScript query run in background, never drawn)
    const SCRIPT: &str = r#"tell application "System Events"
set frontApp to first application process whose frontmost is true
set appName to name of frontApp
set winTitle to ""
set winBounds to ""
try
    set frontWin to front window of frontApp
    set winTitle to name of frontWin
    set {wx, wy} to position of frontWin
    set {ww, wh} to size of frontWin
    set winBounds to (wx as string) & "," & (wy as string) & "," & (ww as string) & "," & (wh as string)
end try
return appName & (character id 9) & winTitle & (character id 9) & winBounds
end tell"#;
    let output = std::process::Command::new("osascript")
        .arg("-e")
        .arg(SCRIPT)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    parse_macos_active_window(&text)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn capture_active_window_platform() -> Option<ActiveWindow> {
    None
}

/// Returns keyboard focus to the previously active external window after a background send.
pub(super) fn restore_previous_window(window: &ActiveWindow) {
    #[cfg(target_os = "linux")]
    {
        if !window.address.is_empty() && hyprland_socket_path().is_some() {
            let cmd = format!("dispatch focuswindow address:{}", window.address);
            std::thread::spawn(move || {
                let _ = hyprland_ipc_request(&cmd);
            });
        }
    }
    #[cfg(target_os = "macos")]
    {
        if !window.app.is_empty() {
            let app_name = window.app.clone();
            std::thread::spawn(move || {
                // ui-text: allow (AppleScript command run in background, never drawn)
                let _ = std::process::Command::new("osascript")
                    .arg("-e")
                    .arg("on run argv\ntell application (item 1 of argv) to activate\nend run")
                    .arg("--")
                    .arg(app_name)
                    .output();
            });
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = window;
    }
}

pub(super) struct CapturedScreenshot {
    pub(super) path: PathBuf,
    pub(super) dimensions: Option<(u32, u32)>,
}

fn screenshot_output_path() -> Result<PathBuf, String> {
    let dir = clarp_core::media::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("quick-summon-captures");
    // i18n: Quick chat window capture, error creating temporary storage for the screenshot
    std::fs::create_dir_all(&dir).map_err(|_| tr!("Could not capture window screenshot"))?;
    Ok(dir.join(format!("window-{}.png", uuid::Uuid::new_v4())))
}

pub(super) fn capture_window_screenshot_blocking(
    active_window: Option<ActiveWindow>,
) -> Result<CapturedScreenshot, String> {
    let path = screenshot_output_path()?;
    let run_ok = capture_screenshot_command(&path, active_window.as_ref());
    if !run_ok {
        let _ = std::fs::remove_file(&path);
        // i18n: Quick chat window capture, error when capturing the selected window fails
        return Err(tr!("Could not capture window screenshot"));
    }
    let bytes = std::fs::read(&path).map_err(|_| {
        let _ = std::fs::remove_file(&path);
        // i18n: Quick chat window capture, error reading the captured screenshot
        tr!("Could not capture window screenshot")
    })?;
    if bytes.is_empty()
        || bytes.len() as u64 > clarp_core::attachments::MAX_UPLOAD_BYTES
        || !clarp_core::media::is_png(&bytes)
    {
        let _ = std::fs::remove_file(&path);
        // i18n: Quick chat window capture, error when the screenshot is unavailable for attachment
        return Err(tr!("Could not capture window screenshot"));
    }
    let dimensions = image::image_dimensions(&path).ok();
    Ok(CapturedScreenshot { path, dimensions })
}

#[cfg(target_os = "linux")]
fn capture_screenshot_command(path: &std::path::Path, active_window: Option<&ActiveWindow>) -> bool {
    if let Some(geom) = active_window.and_then(ActiveWindow::grim_geometry) {
        let ok = std::process::Command::new("grim")
            .arg("-g")
            .arg(&geom)
            .arg(path)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return true;
        }
    }
    std::process::Command::new("grim")
        .arg(path)
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(target_os = "macos")]
fn capture_screenshot_command(path: &std::path::Path, active_window: Option<&ActiveWindow>) -> bool {
    if let Some(id) = active_window.and_then(|w| w.window_id) {
        let ok = std::process::Command::new("screencapture")
            .arg("-x")
            .arg("-l")
            .arg(id.to_string())
            .arg(path)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return true;
        }
    }
    if let Some(rect) = active_window
        .and_then(|w| w.geometry.as_ref())
        .and_then(WindowGeometry::screencapture_rect)
    {
        let ok = std::process::Command::new("screencapture")
            .arg("-x")
            .arg("-R")
            .arg(&rect)
            .arg(path)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return true;
        }
    }
    std::process::Command::new("screencapture")
        .arg("-x")
        .arg(path)
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn capture_screenshot_command(_path: &std::path::Path, _active_window: Option<&ActiveWindow>) -> bool {
    false
}
