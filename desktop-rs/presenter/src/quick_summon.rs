//! Pure headless presenter for Quick-Summon: target list building, target
//! selection/reconciliation, default backend resolution, CLI/IPC wire framing,
//! active-window parsing, and prompt context formatting.

// i18n-screen: quick summon

use std::collections::{HashMap, HashSet};

use clarp_core::protocol::display_name;
use clarp_core::tr;
use serde_json::{Value, json};

use crate::ports::QuickSummonDataPort;

/// CLI flag that summons the floating prompt overlay.
pub const CLI_FLAG: &str = "--quick-summon";

/// Internal single-instance argument carrying pre-captured active window context.
pub const IPC_CONTEXT_FLAG: &str = "--quick-summon-context";
pub const IPC_CONTEXT_PREFIX: &str = "--quick-summon-context=";

/// Sentinel session identifier representing a brand-new anonymous quick chat.
pub const NEW_CHAT_SESSION: &str = "__new__";

/// Maximum recent agents shown in the target selector (excluding "New quick chat").
pub const MAX_RECENT_TARGETS: usize = 8;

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
    pub address: String,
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

    /// Prompt header prepended when active-window context is enabled.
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
        } else if arg == IPC_CONTEXT_FLAG
            && let Some(raw_json) = iter.next()
            && let Ok(value) = serde_json::from_str::<Value>(raw_json)
        {
            parsed.active_window = ActiveWindow::from_json(&value);
        }
    }
    parsed
}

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

pub fn decode_single_instance_args(arguments: &[String]) -> Option<SingleInstanceCommand> {
    let parsed = parse_cli_args(arguments);
    parsed
        .quick_summon
        .then_some(SingleInstanceCommand::QuickSummon {
            context: parsed.active_window,
        })
}

pub fn encode_single_instance_wire(command: &SingleInstanceCommand) -> Vec<u8> {
    clarp_core::instance::encode(&encode_single_instance_args(command))
}

pub fn decode_single_instance_wire(
    buffer: &[u8],
) -> Result<Option<SingleInstanceCommand>, String> {
    let Some(args) = clarp_core::instance::decode(buffer)? else {
        return Ok(None);
    };
    Ok(decode_single_instance_args(&args))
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
                    Some(WindowGeometry { x, y, width, height })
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
        active_window
            .map(ActiveWindow::context_header)
            .unwrap_or_default()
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

/// One row in the Quick-Summon target picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetEntry {
    pub session: String,
    pub name: String,
    pub detail: String,
    pub is_new: bool,
    pub busy: bool,
}

/// Builds the ordered Quick-Summon target list: active agent, "New quick chat",
/// recent agents, and remaining roster agents ordered by recency.
pub fn build_targets(port: &dyn QuickSummonDataPort, recent: &[String]) -> Vec<TargetEntry> {
    let mut entries = Vec::new();
    let mut seen = HashSet::new();
    let selected = port.selected_session();
    let agents = port.roster_agents();

    let push_agent = |entries: &mut Vec<TargetEntry>,
                      seen: &mut HashSet<String>,
                      agent: &clarp_core::protocol::Agent,
                      is_last_active: bool| {
        if agent.janitor || !seen.insert(agent.session.clone()) {
            return;
        }
        let busy = matches!(
            agent.latest_state.as_str(),
            "thinking" | "tool" | "compacting"
        );
        let detail = if is_last_active {
            // i18n: quick-summon target selector subtitle for the currently active agent
            tr!("Last active")
        } else if busy {
            // i18n: quick-summon target selector subtitle when an agent is busy
            tr!("Working")
        } else {
            port.session_tier_label(agent).unwrap_or_else(|| agent.backend.clone())
        };
        entries.push(TargetEntry {
            session: agent.session.clone(),
            name: display_name(agent).to_owned(),
            detail,
            is_new: false,
            busy,
        });
    };

    let by_session: Option<HashMap<&str, &clarp_core::protocol::Agent>> =
        (agents.len() > 16 && !recent.is_empty())
            .then(|| agents.iter().map(|a| (a.session.as_str(), a)).collect());

    if !selected.is_empty() {
        let found = match &by_session {
            Some(map) => map.get(selected).copied(),
            None => agents.iter().find(|a| a.session == selected),
        };
        if let Some(agent) = found {
            push_agent(&mut entries, &mut seen, agent, true);
        }
    }

    entries.push(TargetEntry {
        session: NEW_CHAT_SESSION.to_owned(),
        // i18n: quick-summon target option that starts a fresh quick chat
        name: tr!("New quick chat"),
        // i18n: quick-summon subtitle for starting a new quick chat
        detail: tr!("New session"),
        is_new: true,
        busy: false,
    });

    for session in recent {
        if entries.len() > MAX_RECENT_TARGETS {
            break;
        }
        let found = match &by_session {
            Some(map) => map.get(session.as_str()).copied(),
            None => agents.iter().find(|a| a.session == *session),
        };
        if let Some(agent) = found {
            push_agent(&mut entries, &mut seen, agent, false);
        }
    }

    let remaining = (MAX_RECENT_TARGETS + 1).saturating_sub(entries.len());
    if remaining > 0 {
        let mut by_activity: Vec<&clarp_core::protocol::Agent> = agents
            .iter()
            .filter(|a| !a.janitor && !seen.contains(&a.session))
            .collect();
        if by_activity.len() > remaining {
            by_activity.select_nth_unstable_by_key(remaining, |a| {
                std::cmp::Reverse(a.last_activity)
            });
            by_activity.truncate(remaining);
        }
        by_activity.sort_by_key(|a| std::cmp::Reverse(a.last_activity));
        for agent in by_activity {
            if entries.len() > MAX_RECENT_TARGETS {
                break;
            }
            push_agent(&mut entries, &mut seen, agent, false);
        }
    }

    entries
}

pub fn step_target_index(current: usize, len: usize, delta: i32) -> usize {
    if len == 0 {
        return 0;
    }
    (current as i32 + delta).rem_euclid(len as i32) as usize
}

pub fn reconcile_target_index(
    targets: &[TargetEntry],
    user_picked: bool,
    prev_session: Option<&str>,
) -> usize {
    if user_picked
        && let Some(prev) = prev_session
        && let Some(idx) = targets.iter().position(|t| t.session == prev)
    {
        idx
    } else {
        0
    }
}

pub fn resolve_default_backend(port: &dyn QuickSummonDataPort) -> String {
    let quick = port.quick_start_backend();
    if !quick.is_empty() {
        quick
    } else {
        port.backend_options()
            .first()
            .and_then(|v| v.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("claude")
            .to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clarp_core::protocol::Agent;
    use serde_json::json;

    struct FakeQuickSummonPort {
        selected: String,
        agents: Vec<Agent>,
        quick_backend: String,
        backends: Vec<Value>,
    }

    impl QuickSummonDataPort for FakeQuickSummonPort {
        fn selected_session(&self) -> &str { &self.selected }
        fn roster_agents(&self) -> &[Agent] { &self.agents }
        fn quick_start_backend(&self) -> String { self.quick_backend.clone() }
        fn backend_options(&self) -> Vec<Value> { self.backends.clone() }
    }

    fn agent(session: &str, name: &str, state: &str, activity: i64, janitor: bool) -> Agent {
        Agent {
            session: session.into(),
            persona: name.into(),
            backend: "claude".into(),
            latest_state: state.into(),
            last_activity: activity,
            janitor,
            ..Agent::default()
        }
    }

    #[test]
    fn build_targets_orders_active_then_new_then_recent_then_activity_and_skips_janitors() {
        let port = FakeQuickSummonPort {
            selected: "s2".into(),
            agents: vec![
                agent("s1", "Older", "idle", 10, false),
                agent("s2", "Active", "thinking", 50, false),
                agent("s3", "Recent", "tool", 20, false),
                agent("s4", "Newest", "idle", 99, false),
                agent("j1", "Janitor", "idle", 100, true),
            ],
            quick_backend: String::new(),
            backends: vec![json!({"id": "codex"})],
        };
        let targets = build_targets(&port, &["s3".into()]);
        let sessions: Vec<&str> = targets.iter().map(|t| t.session.as_str()).collect();
        assert_eq!(sessions, vec!["s2", NEW_CHAT_SESSION, "s3", "s4", "s1"]);
        assert_eq!(targets[0].detail, "Last active");
        assert!(targets[0].busy);
        assert!(targets[1].is_new);
        assert_eq!(targets[2].detail, "Working");
        assert_eq!(resolve_default_backend(&port), "codex");
    }

    #[test]
    fn step_and_reconcile_target_index_wrap_and_preserve_user_pick() {
        assert_eq!(step_target_index(0, 3, -1), 2);
        assert_eq!(step_target_index(2, 3, 1), 0);
        let targets = vec![
            TargetEntry { session: "a".into(), name: "A".into(), detail: String::new(), is_new: false, busy: false },
            TargetEntry { session: "b".into(), name: "B".into(), detail: String::new(), is_new: false, busy: false },
        ];
        assert_eq!(reconcile_target_index(&targets, true, Some("b")), 1);
        assert_eq!(reconcile_target_index(&targets, false, Some("b")), 0);
        assert_eq!(reconcile_target_index(&targets, true, Some("gone")), 0);
    }

    #[test]
    fn wire_roundtrip_preserves_active_window_and_geometry() {
        let cmd = SingleInstanceCommand::QuickSummon {
            context: Some(ActiveWindow {
                app: "Firefox".into(),
                title: "Docs".into(),
                address: "0xabc".into(),
                window_id: Some(7),
                geometry: Some(WindowGeometry { x: 10, y: 20, width: 800, height: 600 }),
            }),
        };
        let bytes = encode_single_instance_wire(&cmd);
        assert_eq!(decode_single_instance_wire(&bytes).unwrap(), Some(cmd));
    }

    #[test]
    fn parse_hyprland_and_macos_active_windows_and_format_prompt() {
        let hypr = parse_hyprland_activewindow(r#"{"class":"Code","title":"main.rs","at":[1,2],"size":[100,200]}"#).unwrap();
        assert_eq!(hypr.summary(), "Code · main.rs");
        assert_eq!(hypr.grim_geometry().as_deref(), Some("1,2 100x200"));
        assert_eq!(
            format_prompt_with_context("Explain", Some(&hypr), true),
            "[Active window: Code · main.rs]\n\nExplain"
        );
        assert_eq!(format_prompt_with_context("Explain", Some(&hypr), false), "Explain");

        let mac = parse_macos_active_window("Safari\tPR #42\t0,25,1200,800\t99").unwrap();
        assert_eq!(mac.window_id, Some(99));
        assert_eq!(mac.geometry.as_ref().and_then(WindowGeometry::screencapture_rect).as_deref(), Some("0,25,1200,800"));
    }
}
