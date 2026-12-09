use std::path::PathBuf;
use std::time::Duration;

use clarp_core::tr;
use serde_json::{Value, json};

use super::{CLI_FLAG, IPC_CONTEXT_FLAG, IPC_CONTEXT_PREFIX};

/// Geometry of a desktop window in compositor / screen coordinates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl WindowGeometry {
    pub fn is_valid(&self) -> bool {
        self.width > 0 && self.height > 0
    }

    /// Formats geometry for Wayland `grim -g` (`"x,y wxh"`).
    pub fn grim_spec(&self) -> Option<String> {
        self.is_valid()
            .then(|| format!("{},{} {}x{}", self.x, self.y, self.width, self.height))
    }

    /// Formats geometry for macOS `screencapture -R` (`"x,y,w,h"`).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn screencapture_rect(&self) -> Option<String> {
        self.is_valid()
            .then(|| format!("{},{},{},{}", self.x, self.y, self.width, self.height))
    }

    fn to_json(&self) -> Value {
        json!({
            "x": self.x,
            "y": self.y,
            "width": self.width,
            "height": self.height,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let x = obj.get("x")?.as_i64()? as i32;
        let y = obj.get("y")?.as_i64()? as i32;
        let width = obj.get("width")?.as_i64()? as i32;
        let height = obj.get("height")?.as_i64()? as i32;
        let geom = Self { x, y, width, height };
        geom.is_valid().then_some(geom)
    }
}

/// Metadata captured from the OS window that was active when Quick-Summon was triggered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActiveWindow {
    pub app: String,
    pub title: String,
    /// Compositor window handle (e.g. Hyprland `0x...` address) when available.
    pub address: String,
    /// Native window identifier (e.g. macOS CGWindowID) when available.
    pub window_id: Option<u64>,
    pub geometry: Option<WindowGeometry>,
}

impl ActiveWindow {
    pub fn is_available(&self) -> bool {
        !self.app.trim().is_empty() || !self.title.trim().is_empty()
    }

    /// True when the active window is this desktop app itself.
    pub fn is_self_window(&self) -> bool {
        let app = self.app.trim().to_ascii_lowercase();
        let title = self.title.trim();
        matches!(app.as_str(), "clarp-slint" | "clarp" | "pod")
            || title == "Pod"
            || title.ends_with(" · Pod")
    }

    /// Compact display label (`"App · Title"`), falling back cleanly when one side is empty.
    pub fn summary(&self) -> String {
        let app = self.app.trim();
        let title = self.title.trim();
        match (app.is_empty(), title.is_empty()) {
            (true, true) => String::new(),
            (false, true) => app.to_owned(),
            (true, false) => title.to_owned(),
            (false, false) => {
                if title.eq_ignore_ascii_case(app) {
                    app.to_owned()
                } else {
                    format!("{app} · {title}")
                }
            }
        }
    }

    /// Prompt header prepended when active-window context is enabled (`"[Active window: App · Title]"`).
    pub fn context_header(&self) -> String {
        let summary = self.summary();
        if summary.is_empty() {
            String::new()
        } else {
            format!("[Active window: {summary}]")
        }
    }

    /// Wayland `grim -g` geometry string (`"x,y wxh"`), if valid geometry is present.
    pub fn grim_geometry(&self) -> Option<String> {
        self.geometry.as_ref().and_then(WindowGeometry::grim_spec)
    }

    pub fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        if !self.app.is_empty() {
            obj.insert("app".into(), Value::String(self.app.clone()));
        }
        if !self.title.is_empty() {
            obj.insert("title".into(), Value::String(self.title.clone()));
        }
        if !self.address.is_empty() {
            obj.insert("address".into(), Value::String(self.address.clone()));
        }
        if let Some(id) = self.window_id {
            obj.insert("window_id".into(), Value::from(id));
        }
        if let Some(geom) = &self.geometry
            && geom.is_valid()
        {
            obj.insert("geometry".into(), geom.to_json());
        }
        Value::Object(obj)
    }

    pub fn from_json(value: &Value) -> Option<Self> {
        let obj = value.as_object()?;
        let app = obj
            .get("app")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let address = obj
            .get("address")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let window_id = obj.get("window_id").and_then(Value::as_u64);
        let geometry = obj.get("geometry").and_then(WindowGeometry::from_json);
        let window = Self {
            app,
            title,
            address,
            window_id,
            geometry,
        };
        window.is_available().then_some(window)
    }
}

/// Parsed quick-summon CLI arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliOptions {
    pub quick_summon: bool,
    pub active_window: Option<ActiveWindow>,
}

/// Single-instance IPC command forwarded over the desktop's local Unix launch socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SingleInstanceCommand {
    QuickSummon { context: Option<ActiveWindow> },
}

/// Parses `--quick-summon` and optional serialized context from CLI / IPC arguments.
pub fn parse_cli_args(arguments: &[String]) -> CliOptions {
    let mut parsed = CliOptions::default();
    let mut iter = arguments.iter();
    while let Some(arg) = iter.next() {
        if arg == CLI_FLAG {
            parsed.quick_summon = true;
        } else if let Some(val) = arg.strip_prefix("--quick-summon=") {
            parsed.quick_summon = !matches!(
                val.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            );
        } else if let Some(raw_json) = arg.strip_prefix(IPC_CONTEXT_PREFIX) {
            if let Ok(value) = serde_json::from_str::<Value>(raw_json) {
                parsed.active_window = ActiveWindow::from_json(&value);
            }
        } else if arg == IPC_CONTEXT_FLAG {
            if let Some(raw_json) = iter.next()
                && let Ok(value) = serde_json::from_str::<Value>(raw_json)
            {
                parsed.active_window = ActiveWindow::from_json(&value);
            }
        }
    }
    parsed
}

/// Encodes a single-instance command into CLI arguments transported by `clarp_core::instance`.
pub fn encode_single_instance_args(command: &SingleInstanceCommand) -> Vec<String> {
    match command {
        SingleInstanceCommand::QuickSummon { context } => {
            let mut args = vec![CLI_FLAG.to_owned()];
            if let Some(window) = context.as_ref().filter(|w| w.is_available())
                && let Ok(serialized) = serde_json::to_string(&window.to_json())
            {
                args.push(format!("{IPC_CONTEXT_PREFIX}{serialized}"));
            }
            args
        }
    }
}

/// Decodes a single-instance command from forwarded CLI arguments, if present.
pub fn decode_single_instance_args(arguments: &[String]) -> Option<SingleInstanceCommand> {
    let parsed = parse_cli_args(arguments);
    parsed.quick_summon.then_some(SingleInstanceCommand::QuickSummon {
        context: parsed.active_window,
    })
}

/// Serializes a single-instance command into the Unix launch socket wire framing.
pub fn encode_single_instance_wire(command: &SingleInstanceCommand) -> Vec<u8> {
    clarp_core::instance::encode(&encode_single_instance_args(command))
}

/// Deserializes a single-instance command from a Unix launch socket frame.
pub fn decode_single_instance_wire(buffer: &[u8]) -> Result<Option<SingleInstanceCommand>, String> {
    let Some(args) = clarp_core::instance::decode(buffer)? else {
        return Ok(None);
    };
    Ok(decode_single_instance_args(&args))
}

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

/// Parses Hyprland's `j/activewindow` JSON reply into `ActiveWindow`.
pub fn parse_hyprland_activewindow(raw: &str) -> Option<ActiveWindow> {
    let value: Value = serde_json::from_str(raw.trim()).ok()?;
    let obj = value.as_object()?;
    if obj.is_empty() {
        return None;
    }
    let str_field = |key: &str| {
        obj.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let app = str_field("class")
        .or_else(|| str_field("initialClass"))
        .unwrap_or_default();
    let title = str_field("title")
        .or_else(|| str_field("initialTitle"))
        .unwrap_or_default();
    let address = str_field("address").unwrap_or_default();
    let geometry = match (
        obj.get("at").and_then(Value::as_array),
        obj.get("size").and_then(Value::as_array),
    ) {
        (Some(at), Some(size)) if at.len() >= 2 && size.len() >= 2 => {
            let x = at[0].as_i64().map(|v| v as i32);
            let y = at[1].as_i64().map(|v| v as i32);
            let width = size[0].as_i64().map(|v| v as i32);
            let height = size[1].as_i64().map(|v| v as i32);
            match (x, y, width, height) {
                (Some(x), Some(y), Some(width), Some(height)) if width > 0 && height > 0 => {
                    Some(WindowGeometry {
                        x,
                        y,
                        width,
                        height,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    };
    let window = ActiveWindow {
        app,
        title,
        address,
        window_id: None,
        geometry,
    };
    window.is_available().then_some(window)
}

/// Parses macOS active window query output (`"App\tTitle"` with optional `"\tx,y,w,h"` or `"\tid"`).
pub fn parse_macos_active_window(raw: &str) -> Option<ActiveWindow> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split('\t');
    let app = parts.next().unwrap_or_default().trim().to_owned();
    let title = parts.next().unwrap_or_default().trim().to_owned();
    let mut window_id = None;
    let mut geometry = None;
    for extra in parts {
        let extra = extra.trim();
        if extra.is_empty() {
            continue;
        }
        let coords: Vec<i32> = extra
            .split(',')
            .filter_map(|p| p.trim().parse::<i32>().ok())
            .collect();
        if coords.len() == 4 && coords[2] > 0 && coords[3] > 0 {
            geometry = Some(WindowGeometry {
                x: coords[0],
                y: coords[1],
                width: coords[2],
                height: coords[3],
            });
        } else if let Ok(id) = extra.parse::<u64>() {
            window_id = Some(id);
        }
    }
    let window = ActiveWindow {
        app,
        title,
        address: String::new(),
        window_id,
        geometry,
    };
    window.is_available().then_some(window)
}

/// Formats the final prompt text, prepending the active-window header when enabled.
pub fn format_prompt_with_context(
    prompt: &str,
    active_window: Option<&ActiveWindow>,
    include_context: bool,
) -> String {
    let trimmed = prompt.trim();
    let header = if include_context {
        active_window.map(ActiveWindow::context_header).unwrap_or_default()
    } else {
        String::new()
    };
    match (header.is_empty(), trimmed.is_empty()) {
        (true, true) => String::new(),
        (true, false) => trimmed.to_owned(),
        (false, true) => header,
        (false, false) => format!("{header}\n\n{trimmed}"),
    }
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
        return Err(tr!("Could not capture window screenshot"));
    }
    let bytes = std::fs::read(&path).map_err(|_| {
        let _ = std::fs::remove_file(&path);
        tr!("Could not capture window screenshot")
    })?;
    if bytes.is_empty()
        || bytes.len() as u64 > clarp_core::attachments::MAX_UPLOAD_BYTES
        || !clarp_core::media::is_png(&bytes)
    {
        let _ = std::fs::remove_file(&path);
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

