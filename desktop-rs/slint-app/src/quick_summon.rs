//! System-wide quick-summon floating prompt overlay (`--quick-summon` or
//! `Alt+Space` / `Option+Space`): forwards to an already-running desktop
//! instance over its local Unix launch socket (or opens directly on cold
//! start), captures active OS window metadata and optional window screenshot,
//! and dispatches a prompt to the active agent, a recent agent, or a new
//! quick chat.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use clarp_core::protocol::display_name;
use clarp_core::tr;
use clarp_engine::{Change, Engine};
use serde_json::{Value, json};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{
    App, AppWindow, QuickSummonBridge, QuickSummonTarget, commands, mention_view, model_sync,
    pump_now, with_window,
};

// i18n-screen: quick summon

/// Overlay name owned by this module in `AppWindow.overlay`.
pub const OVERLAY: &str = "quick-summon";

/// CLI flag that summons the floating prompt overlay.
pub const CLI_FLAG: &str = "--quick-summon";

/// Internal single-instance argument carrying pre-captured active window context
/// from the invoking process before the running window takes focus.
pub const IPC_CONTEXT_FLAG: &str = "--quick-summon-context";
pub const IPC_CONTEXT_PREFIX: &str = "--quick-summon-context=";

/// Sentinel session identifier representing a brand-new anonymous quick chat.
pub const NEW_CHAT_SESSION: &str = "__new__";

/// Maximum recent agents shown in the target selector (excluding "New quick chat").
const MAX_RECENT_TARGETS: usize = 8;

/// Duration the post-send confirmation toast stays visible.
const TOAST_DURATION: Duration = Duration::from_millis(2600);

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
fn restore_previous_window(window: &ActiveWindow) {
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

struct CapturedScreenshot {
    path: PathBuf,
    dimensions: Option<(u32, u32)>,
}

fn screenshot_output_path() -> Result<PathBuf, String> {
    let dir = clarp_core::media::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("quick-summon-captures");
    std::fs::create_dir_all(&dir).map_err(|_| tr!("Could not capture window screenshot"))?;
    Ok(dir.join(format!("window-{}.png", uuid::Uuid::new_v4())))
}

fn capture_window_screenshot_blocking(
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

// ---- Runtime state & Slint bridge ------------------------------------------

#[derive(Clone)]
struct TargetEntry {
    session: String,
    name: String,
    detail: String,
    is_new: bool,
    busy: bool,
}

enum PendingDispatch {
    WaitingNewAgent {
        text: String,
        screenshot_path: Option<PathBuf>,
        open_in_main: bool,
        restore_window: Option<ActiveWindow>,
    },
    WaitingUpload {
        session: String,
        target_name: String,
        text: String,
        open_in_main: bool,
        restore_window: Option<ActiveWindow>,
    },
}

#[derive(Default)]
struct State {
    targets: Vec<TargetEntry>,
    target_index: usize,
    user_picked_target: bool,
    active_window: Option<ActiveWindow>,
    invoked_externally: bool,
    screenshot_path: Option<PathBuf>,
    screenshot_label: String,
    capturing_screenshot: bool,
    capture_generation: u64,
    pending: Option<PendingDispatch>,
    focus_seq: i32,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    static TOAST_TIMER: slint::Timer = slint::Timer::default();
}

/// True while the Quick-Summon overlay is visible.
pub fn is_open(app: &App) -> bool {
    *app.overlay.borrow() == OVERLAY
}

fn build_targets(engine: &Engine, recent: &[String]) -> Vec<TargetEntry> {
    let mut entries = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let selected = engine.selected_session();

    let push_agent = |entries: &mut Vec<TargetEntry>,
                      seen: &mut std::collections::HashSet<String>,
                      agent: &clarp_core::protocol::Agent,
                      is_last_active: bool| {
        if agent.janitor || !seen.insert(agent.session.clone()) {
            return;
        }
        let busy = matches!(agent.latest_state.as_str(), "thinking" | "tool" | "compacting");
        let detail = if is_last_active {
            // i18n: quick-summon target selector subtitle for the currently active agent
            tr!("Last active")
        } else if busy {
            // i18n: quick-summon target selector subtitle when an agent is busy
            tr!("Working")
        } else {
            agent.backend.clone()
        };
        entries.push(TargetEntry {
            session: agent.session.clone(),
            name: display_name(agent).to_owned(),
            detail,
            is_new: false,
            busy,
        });
    };

    // 1. Default target: currently active agent.
    if !selected.is_empty()
        && let Some(agent) = engine.roster().find(selected)
    {
        push_agent(&mut entries, &mut seen, agent, true);
    }

    // 2. "New quick chat" right after the active agent (or first when no agents exist yet).
    entries.push(TargetEntry {
        session: NEW_CHAT_SESSION.to_owned(),
        // i18n: quick-summon target option that starts a fresh quick chat
        name: tr!("New quick chat"),
        // i18n: quick-summon subtitle for starting a new quick chat
        detail: tr!("New session"),
        is_new: true,
        busy: false,
    });

    // 3. Recently opened agents in this window.
    for session in recent {
        if entries.len() > MAX_RECENT_TARGETS {
            break;
        }
        if let Some(agent) = engine.roster().find(session) {
            push_agent(&mut entries, &mut seen, agent, false);
        }
    }

    // 4. Remaining agents sorted by most recent activity.
    let mut by_activity: Vec<&clarp_core::protocol::Agent> = engine
        .roster()
        .agents()
        .iter()
        .filter(|a| !a.janitor && !seen.contains(&a.session))
        .collect();
    by_activity.sort_by(|a, b| b.last_activity.cmp(&a.last_activity));
    for agent in by_activity {
        if entries.len() > MAX_RECENT_TARGETS {
            break;
        }
        push_agent(&mut entries, &mut seen, agent, false);
    }

    entries
}

fn sync_bridge(app: &App, window: &AppWindow) {
    let bridge = window.global::<QuickSummonBridge>();
    let connected = app.engine.borrow().connected();
    bridge.set_can_send(connected);

    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.targets.is_empty() {
            state.target_index = 0;
        } else if state.target_index >= state.targets.len() {
            state.target_index = 0;
        }

        let rows: Vec<QuickSummonTarget> = state
            .targets
            .iter()
            .map(|t| QuickSummonTarget {
                session: t.session.clone().into(),
                name: t.name.clone().into(),
                detail: t.detail.clone().into(),
                is_new: t.is_new,
                busy: t.busy,
            })
            .collect();
        model_sync::sync_model_rc(&bridge.get_targets(), rows, |m| bridge.set_targets(m));
        bridge.set_target_index(state.target_index as i32);

        if let Some(selected) = state.targets.get(state.target_index) {
            bridge.set_target_name(selected.name.clone().into());
            bridge.set_target_is_new(selected.is_new);
        } else {
            bridge.set_target_name(tr!("New quick chat").into());
            bridge.set_target_is_new(true);
        }

        let win_label = state
            .active_window
            .as_ref()
            .map(ActiveWindow::summary)
            .unwrap_or_default();
        bridge.set_active_window_label(win_label.into());
        bridge.set_capturing_screenshot(state.capturing_screenshot);
        bridge.set_has_screenshot(state.screenshot_path.is_some());
        bridge.set_screenshot_label(state.screenshot_label.clone().into());
    });
}

fn bump_focus(window: &AppWindow) {
    let seq = STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.focus_seq = state.focus_seq.wrapping_add(1);
        state.focus_seq
    });
    window.global::<QuickSummonBridge>().set_focus_seq(seq);
}

fn show_toast(window: &AppWindow, message: impl Into<String>) {
    let message = message.into();
    window.global::<QuickSummonBridge>().set_toast(message.into());
    TOAST_TIMER.with(|timer| {
        timer.start(slint::TimerMode::SingleShot, TOAST_DURATION, || {
            if let Some(window) = crate::window() {
                window.global::<QuickSummonBridge>().set_toast("".into());
            }
        });
    });
}

/// Opens the Quick-Summon floating spotlight overlay.
pub fn open(
    app: &Rc<App>,
    window: &AppWindow,
    active_window: Option<ActiveWindow>,
    invoked_externally: bool,
) {
    if app.switcher.borrow().open {
        commands::close_switcher(app, window, None);
    }
    let active_window = active_window.filter(|w| w.is_available() && !w.is_self_window());
    let targets = {
        let engine = app.engine.borrow();
        let recent = app.recent.borrow();
        build_targets(&engine, &recent)
    };
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.targets = targets;
        state.target_index = 0;
        state.user_picked_target = false;
        state.active_window = active_window;
        state.invoked_externally = invoked_externally;
        state.screenshot_path = None;
        state.screenshot_label.clear();
        state.capturing_screenshot = false;
        state.capture_generation = state.capture_generation.wrapping_add(1);
    });

    let bridge = window.global::<QuickSummonBridge>();
    bridge.set_prompt("".into());
    bridge.set_picker_open(false);
    bridge.set_include_window_context(true);
    bridge.set_status_note("".into());
    sync_bridge(app, window);
    commands::open_overlay(app, window, OVERLAY);
    bump_focus(window);
}

/// Dismisses the Quick-Summon overlay cleanly.
pub fn dismiss(app: &Rc<App>, window: &AppWindow) {
    let restore = STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.capturing_screenshot = false;
        state.capture_generation = state.capture_generation.wrapping_add(1);
        let prev = state.active_window.take();
        let external = std::mem::take(&mut state.invoked_externally);
        external.then_some(prev).flatten()
    });
    let bridge = window.global::<QuickSummonBridge>();
    bridge.set_picker_open(false);
    bridge.set_status_note("".into());
    if is_open(app) {
        commands::close_overlay(app, window);
    }
    if let Some(prev) = restore {
        restore_previous_window(&prev);
    }
}

fn step_target(app: &App, window: &AppWindow, delta: i32) {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        let len = state.targets.len();
        if len == 0 {
            return;
        }
        let next = (state.target_index as i32 + delta).rem_euclid(len as i32) as usize;
        state.target_index = next;
        state.user_picked_target = true;
    });
    sync_bridge(app, window);
    bump_focus(window);
}

fn choose_target(app: &App, window: &AppWindow, index: i32) {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if let Ok(idx) = usize::try_from(index)
            && idx < state.targets.len()
        {
            state.target_index = idx;
            state.user_picked_target = true;
        }
    });
    window.global::<QuickSummonBridge>().set_picker_open(false);
    sync_bridge(app, window);
    bump_focus(window);
}

fn start_screenshot_capture(app: &App, window: &AppWindow) {
    let (generation, active_window) = STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        if state.capturing_screenshot {
            return (0, None);
        }
        state.capturing_screenshot = true;
        state.capture_generation = state.capture_generation.wrapping_add(1);
        (state.capture_generation, state.active_window.clone())
    });
    if generation == 0 {
        return;
    }
    window.global::<QuickSummonBridge>().set_status_note("".into());
    sync_bridge(app, window);

    std::thread::spawn(move || {
        let result = capture_window_screenshot_blocking(active_window);
        let _ = slint::invoke_from_event_loop(move || {
            with_window(|app, window| {
                let stale = STATE.with(|cell| {
                    let mut state = cell.borrow_mut();
                    if state.capture_generation != generation {
                        return true;
                    }
                    state.capturing_screenshot = false;
                    match &result {
                        Ok(shot) => {
                            state.screenshot_path = Some(shot.path.clone());
                            state.screenshot_label = match shot.dimensions {
                                // i18n: quick-summon attached screenshot chip label with pixel dimensions
                                Some((w, h)) => tr!("Window screenshot · {}×{}", w, h),
                                // i18n: quick-summon attached screenshot chip label without dimensions
                                None => tr!("Window screenshot"),
                            };
                        }
                        Err(_) => {
                            state.screenshot_path = None;
                            state.screenshot_label.clear();
                        }
                    }
                    false
                });
                if stale {
                    if let Ok(shot) = result {
                        let _ = std::fs::remove_file(shot.path);
                    }
                    return;
                }
                if let Err(message) = result {
                    window
                        .global::<QuickSummonBridge>()
                        .set_status_note(message.into());
                }
                sync_bridge(app, window);
                bump_focus(window);
            });
        });
    });
}

fn remove_screenshot(app: &App, window: &AppWindow) {
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.screenshot_path = None;
        state.screenshot_label.clear();
        state.capturing_screenshot = false;
        state.capture_generation = state.capture_generation.wrapping_add(1);
    });
    window.global::<QuickSummonBridge>().set_status_note("".into());
    sync_bridge(app, window);
    bump_focus(window);
}

fn complete_dispatch_ui(
    app: &Rc<App>,
    window: &AppWindow,
    session: &str,
    target_name: &str,
    open_in_main: bool,
    restore_window: Option<ActiveWindow>,
) {
    if open_in_main {
        if window.get_surface() != "chats" {
            window.set_surface("chats".into());
        }
        app.engine.borrow_mut().select(session);
        pump_now(app);
        app.focus_composer();
    } else {
        // i18n: quick-summon confirmation toast after sending a prompt in the background; {} is the agent's name
        show_toast(window, tr!("Sent to {}", target_name));
        if let Some(prev) = restore_window {
            restore_previous_window(&prev);
        }
    }
}

fn submit(app: &Rc<App>, window: &AppWindow, force_open_in_main: bool) {
    let bridge = window.global::<QuickSummonBridge>();
    if !app.engine.borrow().connected() {
        // i18n: quick-summon inline warning when no Host is connected
        bridge.set_status_note(tr!("Connect to a Host before sending").into());
        return;
    }

    let raw_prompt = bridge.get_prompt().to_string();
    let include_ctx = bridge.get_include_window_context();
    let open_in_main = force_open_in_main || bridge.get_open_in_main();

    let (target, active_window, screenshot_path, invoked_externally) = STATE.with(|cell| {
        let state = cell.borrow();
        (
            state.targets.get(state.target_index).cloned(),
            state.active_window.clone(),
            state.screenshot_path.clone(),
            state.invoked_externally,
        )
    });

    if raw_prompt.trim().is_empty() && screenshot_path.is_none() {
        // i18n: quick-summon inline hint when submitting an empty prompt without a screenshot
        bridge.set_status_note(tr!("Type a prompt or attach a screenshot").into());
        return;
    }

    let final_text = format_prompt_with_context(&raw_prompt, active_window.as_ref(), include_ctx);
    let restore_window = if invoked_externally && !open_in_main {
        active_window.clone()
    } else {
        None
    };

    // Determine target session: explicit @agent mention in prompt overrides default pill.
    let target_session = target
        .as_ref()
        .map(|t| t.session.clone())
        .unwrap_or_else(|| NEW_CHAT_SESSION.to_owned());

    let mention_target = if target_session != NEW_CHAT_SESSION {
        let candidates = mention_view::candidates(&app.engine.borrow());
        mention_view::route(&candidates, &target_session, &raw_prompt)
    } else {
        None
    };

    let effective_session = mention_target
        .as_ref()
        .map(|c| c.session.clone())
        .unwrap_or(target_session);

    // Clear overlay UI state before dispatching.
    STATE.with(|cell| {
        let mut state = cell.borrow_mut();
        state.screenshot_path = None;
        state.screenshot_label.clear();
        state.capturing_screenshot = false;
        state.invoked_externally = false;
    });
    bridge.set_prompt("".into());
    bridge.set_picker_open(false);
    bridge.set_status_note("".into());

    if effective_session == NEW_CHAT_SESSION {
        let backend = {
            let engine = app.engine.borrow();
            let quick = engine.quick_start_backend();
            if !quick.is_empty() {
                quick
            } else {
                engine
                    .backend_options()
                    .first()
                    .and_then(|v| v.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("claude")
                    .to_owned()
            }
        };
        let started = app.engine.borrow_mut().start_anonymous_agent(&backend, "", "");
        if !started {
            // i18n: quick-summon inline warning when a new anonymous chat could not be started
            bridge.set_status_note(tr!("No backend available for a new chat").into());
            return;
        }
        STATE.with(|cell| {
            cell.borrow_mut().pending = Some(PendingDispatch::WaitingNewAgent {
                text: final_text,
                screenshot_path,
                open_in_main,
                restore_window,
            });
        });
        if is_open(app) {
            commands::close_overlay(app, window);
        }
        // i18n: quick-summon toast while a new quick chat is being created
        show_toast(window, tr!("Starting new chat…"));
        pump_now(app);
        return;
    }

    let target_name = app.engine.borrow().chat_name(&effective_session);
    if is_open(app) {
        commands::close_overlay(app, window);
    }
    dispatch_to_existing_session(
        app,
        window,
        &effective_session,
        &target_name,
        &final_text,
        screenshot_path,
        open_in_main,
        restore_window,
    );
}

#[allow(clippy::too_many_arguments)]
fn dispatch_to_existing_session(
    app: &Rc<App>,
    window: &AppWindow,
    session: &str,
    target_name: &str,
    text: &str,
    screenshot_path: Option<PathBuf>,
    open_in_main: bool,
    restore_window: Option<ActiveWindow>,
) {
    if let Some(path) = screenshot_path {
        let ready_now = {
            let mut engine = app.engine.borrow_mut();
            engine.attach_file(session, &path);
            engine.can_send(session)
        };
        if ready_now {
            app.engine
                .borrow_mut()
                .send_composer_to(session, session, text, false);
            pump_now(app);
            complete_dispatch_ui(app, window, session, target_name, open_in_main, restore_window);
        } else {
            STATE.with(|cell| {
                cell.borrow_mut().pending = Some(PendingDispatch::WaitingUpload {
                    session: session.to_owned(),
                    target_name: target_name.to_owned(),
                    text: text.to_owned(),
                    open_in_main,
                    restore_window,
                });
            });
            // i18n: quick-summon toast while a window screenshot is uploading to a remote Host
            show_toast(window, tr!("Uploading screenshot…"));
            pump_now(app);
        }
    } else {
        app.engine.borrow_mut().send_to(session, text, false);
        pump_now(app);
        complete_dispatch_ui(app, window, session, target_name, open_in_main, restore_window);
    }
}

/// Follows engine changes for live target refresh, new-chat creation, and screenshot uploads.
pub fn refresh(app: &Rc<App>, window: &AppWindow, changes: &[Change]) {
    // 1. Refresh target list while Quick-Summon is open (important on cold start).
    if is_open(app)
        && changes.iter().any(|c| {
            matches!(
                c,
                Change::Roster | Change::Selection | Change::Connection
            )
        })
    {
        let new_targets = {
            let engine = app.engine.borrow();
            let recent = app.recent.borrow();
            build_targets(&engine, &recent)
        };
        STATE.with(|cell| {
            let mut state = cell.borrow_mut();
            let prev_session = state
                .targets
                .get(state.target_index)
                .map(|t| t.session.clone());
            state.targets = new_targets;
            if state.user_picked_target
                && let Some(prev) = prev_session
                && let Some(idx) = state.targets.iter().position(|t| t.session == prev)
            {
                state.target_index = idx;
            } else {
                state.target_index = 0;
            }
        });
        sync_bridge(app, window);
    }

    // 2. Drive any pending background dispatch (new quick chat or remote screenshot upload).
    let pending = STATE.with(|cell| cell.borrow_mut().pending.take());
    let Some(pending) = pending else { return };

    match pending {
        PendingDispatch::WaitingNewAgent {
            text,
            screenshot_path,
            open_in_main,
            restore_window,
        } => {
            let created_session = changes.iter().find_map(|c| match c {
                Change::AgentMutated(session) => Some(session.clone()),
                _ => None,
            });
            if let Some(session) = created_session {
                let target_name = app.engine.borrow().chat_name(&session);
                dispatch_to_existing_session(
                    app,
                    window,
                    &session,
                    &target_name,
                    &text,
                    screenshot_path,
                    open_in_main,
                    restore_window,
                );
            } else if changes.iter().any(|c| matches!(c, Change::Error | Change::LaunchPoolEmpty))
                && !app.engine.borrow().error().is_empty()
            {
                // Drop pending dispatch on creation failure; Engine already shows the error banner.
            } else {
                STATE.with(|cell| {
                    cell.borrow_mut().pending = Some(PendingDispatch::WaitingNewAgent {
                        text,
                        screenshot_path,
                        open_in_main,
                        restore_window,
                    });
                });
            }
        }
        PendingDispatch::WaitingUpload {
            session,
            target_name,
            text,
            open_in_main,
            restore_window,
        } => {
            let composer_changed = changes
                .iter()
                .any(|c| matches!(c, Change::Composer(s) if s == &session));
            if !composer_changed {
                STATE.with(|cell| {
                    cell.borrow_mut().pending = Some(PendingDispatch::WaitingUpload {
                        session,
                        target_name,
                        text,
                        open_in_main,
                        restore_window,
                    });
                });
                return;
            }
            let (ready, failed) = {
                let engine = app.engine.borrow();
                let attachments = engine.attachments(&session);
                let failed = attachments
                    .iter()
                    .any(|a| a.get("status").and_then(Value::as_str) == Some("failed"));
                (engine.can_send(&session), failed)
            };
            if ready {
                app.engine
                    .borrow_mut()
                    .send_composer_to(&session, &session, &text, false);
                pump_now(app);
                complete_dispatch_ui(
                    app,
                    window,
                    &session,
                    &target_name,
                    open_in_main,
                    restore_window,
                );
            } else if !failed {
                STATE.with(|cell| {
                    cell.borrow_mut().pending = Some(PendingDispatch::WaitingUpload {
                        session,
                        target_name,
                        text,
                        open_in_main,
                        restore_window,
                    });
                });
            }
        }
    }
}

/// Intercepts `Alt+Space` / `Opt+Space` to toggle Quick-Summon and ensures
/// `Escape` / `Tab` / `Shift+Tab` stay scoped to Quick-Summon while open.
pub fn intercept_shortcut(
    text: &str,
    control: bool,
    alt: bool,
    shift: bool,
    meta: bool,
    repeat: bool,
) -> bool {
    let (Some(app), Some(window)) = (crate::app(), crate::window()) else {
        return false;
    };
    let is_space = text == " " || text == "\u{a0}";
    if !repeat && alt && !control && !shift && !meta && is_space {
        if is_open(&app) {
            dismiss(&app, &window);
            return true;
        }
        if app.overlay.borrow().is_empty() && !app.switcher.borrow().open {
            open(&app, &window, capture_active_window(), false);
            return true;
        }
        return false;
    }

    if !is_open(&app) {
        return false;
    }

    let escape_key = slint::SharedString::from(slint::platform::Key::Escape);
    if text == escape_key.as_str() {
        dismiss(&app, &window);
        return true;
    }

    let tab_key = slint::SharedString::from(slint::platform::Key::Tab);
    let backtab_key = slint::SharedString::from(slint::platform::Key::Backtab);
    if !control && !alt && !meta {
        if text == tab_key.as_str() {
            step_target(&app, &window, if shift { -1 } else { 1 });
            return true;
        }
        if text == backtab_key.as_str() {
            step_target(&app, &window, -1);
            return true;
        }
    }

    false
}

/// Wires the `QuickSummonBridge` Slint global callbacks to Rust handlers.
pub fn wire(window: &AppWindow) {
    let bridge = window.global::<QuickSummonBridge>();
    bridge.set_targets(ModelRc::new(VecModel::<QuickSummonTarget>::default()));

    bridge.on_submit(|force_open| {
        with_window(|app, window| submit(app, window, force_open));
    });
    bridge.on_dismiss(|| {
        with_window(|app, window| dismiss(app, window));
    });
    bridge.on_step_target(|delta| {
        with_window(|app, window| step_target(app, window, delta));
    });
    bridge.on_choose_target(|index| {
        with_window(|app, window| choose_target(app, window, index));
    });
    bridge.on_toggle_window_context(|| {
        with_window(|_, window| {
            let bridge = window.global::<QuickSummonBridge>();
            bridge.set_include_window_context(!bridge.get_include_window_context());
            bump_focus(window);
        });
    });
    bridge.on_capture_screenshot(|| {
        with_window(|app, window| start_screenshot_capture(app, window));
    });
    bridge.on_remove_screenshot(|| {
        with_window(|app, window| remove_screenshot(app, window));
    });
    bridge.on_toggle_open_in_main(|| {
        with_window(|_, window| {
            let bridge = window.global::<QuickSummonBridge>();
            bridge.set_open_in_main(!bridge.get_open_in_main());
            bump_focus(window);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_hyprland_activewindow_json_geometry_and_context_header() {
        let raw = r#"{
            "address": "0x55a1b2c3d4e0",
            "mapped": true,
            "at": [120, 80],
            "size": [1440, 900],
            "workspace": { "id": 2, "name": "2" },
            "class": "firefox",
            "title": "Pull Request #42 · GitHub",
            "initialClass": "firefox",
            "initialTitle": "Mozilla Firefox"
        }"#;
        let window = parse_hyprland_activewindow(raw).expect("valid activewindow json");
        assert_eq!(window.app, "firefox");
        assert_eq!(window.title, "Pull Request #42 · GitHub");
        assert_eq!(window.address, "0x55a1b2c3d4e0");
        assert_eq!(
            window.geometry,
            Some(WindowGeometry {
                x: 120,
                y: 80,
                width: 1440,
                height: 900
            })
        );
        assert_eq!(window.grim_geometry().as_deref(), Some("120,80 1440x900"));
        assert_eq!(
            window.context_header(),
            "[Active window: firefox · Pull Request #42 · GitHub]"
        );
        assert!(!window.is_self_window());
    }

    #[test]
    fn hyprland_parser_handles_fallbacks_negative_coords_and_empty_json() {
        // Fallback to initialClass/initialTitle and negative multi-monitor origin.
        let raw = r#"{
            "at": [-1920, 0],
            "size": [1920, 1080],
            "class": "",
            "title": "",
            "initialClass": "Code",
            "initialTitle": "quick_summon.rs"
        }"#;
        let window = parse_hyprland_activewindow(raw).expect("initialClass fallback");
        assert_eq!(window.grim_geometry().as_deref(), Some("-1920,0 1920x1080"));
        assert_eq!(window.context_header(), "[Active window: Code · quick_summon.rs]");

        // Zero size produces no grim geometry while preserving title/app context.
        let zero = r#"{"at":[0,0],"size":[0,0],"class":"Alacritty","title":"zsh"}"#;
        let window = parse_hyprland_activewindow(zero).expect("zero geometry still yields context");
        assert_eq!(window.grim_geometry(), None);
        assert_eq!(window.context_header(), "[Active window: Alacritty · zsh]");

        // Empty Hyprland response when no window is focused.
        assert_eq!(parse_hyprland_activewindow("{}"), None);
        assert_eq!(parse_hyprland_activewindow("not json"), None);
    }

    #[test]
    fn parses_macos_active_window_output_and_formats_prompt_with_context() {
        let win = parse_macos_active_window("Safari\tDocs\t100,50,1280,800\t4242")
            .expect("macos active window");
        assert_eq!(win.app, "Safari");
        assert_eq!(win.title, "Docs");
        assert_eq!(win.window_id, Some(4242));
        assert_eq!(win.grim_geometry().as_deref(), Some("100,50 1280x800"));
        assert_eq!(
            format_prompt_with_context("Summarize this page", Some(&win), true),
            "[Active window: Safari · Docs]\n\nSummarize this page"
        );
        assert_eq!(
            format_prompt_with_context("Summarize this page", Some(&win), false),
            "Summarize this page"
        );
        assert_eq!(
            format_prompt_with_context("   ", Some(&win), true),
            "[Active window: Safari · Docs]"
        );
    }

    #[test]
    fn detects_self_window_cleanly() {
        let self_app = ActiveWindow {
            app: "clarp-slint".into(),
            title: "Rachel · Pod".into(),
            ..Default::default()
        };
        assert!(self_app.is_self_window());

        let other = ActiveWindow {
            app: "kitty".into(),
            title: "vim main.rs".into(),
            ..Default::default()
        };
        assert!(!other.is_self_window());
    }

    #[test]
    fn parses_cli_quick_summon_flags_and_ignores_unrelated_flags() {
        assert!(!parse_cli_args(&args(&["--no-new-agent"])).quick_summon);
        assert!(parse_cli_args(&args(&["--quick-summon"])).quick_summon);
        assert!(parse_cli_args(&args(&["--quick-summon=true"])).quick_summon);
        assert!(!parse_cli_args(&args(&["--quick-summon=false"])).quick_summon);
        assert!(
            parse_cli_args(&args(&["--theme", "studio-dark", "--quick-summon"])).quick_summon
        );
    }

    #[test]
    fn single_instance_command_round_trips_over_args_and_wire_framing() {
        let context = ActiveWindow {
            app: "Firefox".into(),
            title: "Design Spec".into(),
            address: "0xdeadbeef".into(),
            window_id: Some(77),
            geometry: Some(WindowGeometry {
                x: 40,
                y: 60,
                width: 1200,
                height: 800,
            }),
        };
        let cmd = SingleInstanceCommand::QuickSummon {
            context: Some(context.clone()),
        };

        // Argument list round-trip.
        let encoded_args = encode_single_instance_args(&cmd);
        assert_eq!(encoded_args[0], CLI_FLAG);
        assert!(encoded_args[1].starts_with(IPC_CONTEXT_PREFIX));
        assert_eq!(decode_single_instance_args(&encoded_args), Some(cmd.clone()));
        // Unknown flags remain compatible with `clarp_core::launch::parse`.
        assert!(clarp_core::launch::parse(&encoded_args).is_ok());

        // Wire framing round-trip via `clarp_core::instance`.
        let wire = encode_single_instance_wire(&cmd);
        assert_eq!(decode_single_instance_wire(&wire[..3]), Ok(None));
        assert_eq!(decode_single_instance_wire(&wire), Ok(Some(cmd)));

        // Command without active window context also round-trips cleanly.
        let bare = SingleInstanceCommand::QuickSummon { context: None };
        let bare_wire = encode_single_instance_wire(&bare);
        assert_eq!(decode_single_instance_wire(&bare_wire), Ok(Some(bare)));
    }
}
