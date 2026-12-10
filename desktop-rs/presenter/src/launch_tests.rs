use super::*;
use clarp_core::protocol::Agent;
use serde_json::json;

#[derive(Default)]
struct FakeLaunchPort {
    connected: bool,
    error: String,
    last_backend: String,
    last_dir: String,
    backends: Vec<Value>,
    models: Vec<Value>,
    efforts: Vec<Value>,
    contacts: Vec<Value>,
    agents: Vec<Agent>,
    starting: String,
    launch_dirs: Vec<Value>,
    dirs_loading: bool,
    catalog_pending: bool,
    keyboard_focus: bool,
    suggestions: Vec<String>,
    favorites: Vec<String>,
    mcp: Vec<Value>,
    can_resume: bool,
    can_fork: bool,
    past: Vec<Value>,
    past_loading: bool,
}

impl LaunchDataPort for FakeLaunchPort {
    fn connected(&self) -> bool { self.connected }
    fn error(&self) -> &str { &self.error }
    fn last_backend(&self) -> String { self.last_backend.clone() }
    fn last_working_directory(&self) -> String { self.last_dir.clone() }
    fn backend_options(&self) -> Vec<Value> { self.backends.clone() }
    fn models_for_backend(&self, _b: &str) -> Vec<Value> { self.models.clone() }
    fn efforts_for_model(&self, _b: &str, _m: &str) -> Vec<Value> { self.efforts.clone() }
    fn matching_contacts(&self, query: &str) -> Vec<Value> {
        let q = query.trim().to_lowercase();
        self.contacts
            .iter()
            .filter(|c| {
                q.is_empty()
                    || c.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|n| n.to_lowercase().contains(&q))
            })
            .cloned()
            .collect()
    }
    fn roster_agents(&self) -> &[Agent] { &self.agents }
    fn starting_contact(&self) -> String { self.starting.clone() }
    fn launch_directories(&self) -> &[Value] { &self.launch_dirs }
    fn launch_directories_loading(&self) -> bool { self.dirs_loading }
    fn model_catalog_pending(&self) -> bool { self.catalog_pending }
    fn keyboard_focus(&self) -> bool { self.keyboard_focus }
    fn directory_suggestions(&self) -> Vec<String> { self.suggestions.clone() }
    fn favorite_paths(&self) -> Vec<String> { self.favorites.clone() }
    fn available_mcp_servers(&self) -> &[Value] { &self.mcp }
    fn backend_supports_resume(&self, _b: &str) -> bool { self.can_resume }
    fn backend_supports_fork(&self, _b: &str) -> bool { self.can_fork }
    fn past_sessions(&self) -> &[Value] { &self.past }
    fn past_sessions_loading(&self) -> bool { self.past_loading }
}

fn base_port() -> FakeLaunchPort {
    FakeLaunchPort {
        connected: true,
        last_backend: "claude".into(),
        last_dir: "/work/repo".into(),
        backends: vec![
            json!({"id": "claude", "label": "Claude"}),
            json!({"id": "codex", "label": "Codex"}),
        ],
        models: vec![
            json!({"id": "", "label": "Default"}),
            json!({"id": "opus", "label": "Opus 4.6"}),
        ],
        efforts: vec![json!({"id": "high", "label": "High"})],
        contacts: vec![
            json!({"name": "Zed", "description": "Infra"}),
            json!({"name": "Ada", "description": "Design"}),
        ],
        agents: vec![Agent {
            session: "s-live".into(),
            persona: "LiveBot".into(),
            backend: "claude".into(),
            ..Agent::default()
        }],
        mcp: vec![json!({"name": "github"}), Value::String("linear".into())],
        ..Default::default()
    }
}

#[test]
fn backend_monograms_distinguish_claude_and_codex() {
    assert_eq!(backend_monogram("claude", "Claude"), "Cl");
    assert_eq!(backend_monogram("codex", "Codex"), "Cx");
    assert_eq!(backend_monogram("agy-acp", "Antigravity"), "Ag");
    assert_eq!(backend_monogram("custom", "zebra"), "Z");
}

#[test]
fn path_label_and_choices_handle_trailing_slashes_and_empty_default() {
    assert_eq!(path_label("/home/fake/src/"), "src");
    assert_eq!(path_label("/home/fake/notes"), "notes");
    assert_eq!(path_label("~"), "~");
    let vals = vec![
        json!({"id": "", "label": "Server default"}),
        json!({"id": "opus", "label": ""}),
    ];
    assert_eq!(choices(&vals), vec![("opus".into(), "opus".into())]);
}

#[test]
fn hub_rows_sort_idle_contacts_and_append_active_chats_when_show_all() {
    let port = base_port();
    let idle = hub_rows(&port, "", false);
    assert_eq!(idle.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), vec!["Ada", "Zed"]);

    let all = hub_rows(&port, "", true);
    assert_eq!(all.len(), 3);
    assert_eq!(all[2].name, "LiveBot");
    assert!(all[2].in_chat);
}

#[test]
fn project_hub_sets_confirm_label_for_open_chat_vs_create_chat_and_keyboard_focus() {
    let mut port = base_port();
    port.keyboard_focus = true;
    let state = HubState {
        backend: "claude".into(),
        model: "opus".into(),
        effort: "high".into(),
        show_all: true,
        selected_key: "agent:s-live".into(),
        directory: "/work/repo".into(),
        ..Default::default()
    };
    let vm = project_hub(&port, &state, false);
    assert!(vm.can_confirm);
    assert_eq!(vm.confirm_label, "Open chat · Enter");
    assert_eq!(vm.model_summary, "Opus 4.6 · High");
    assert_eq!(vm.provider_index, 0);
}

#[test]
fn can_confirm_blocks_when_disconnected_or_empty_new_contact_name() {
    let mut port = base_port();
    let mut state = HubState {
        backend: "claude".into(),
        new_contact: true,
        name: "   ".into(),
        ..Default::default()
    };
    assert!(!can_confirm(&port, &state));
    state.name = "Nova".into();
    assert!(can_confirm(&port, &state));
    port.connected = false;
    assert!(!can_confirm(&port, &state));
}

#[test]
fn directory_choices_fall_back_to_home_for_empty_query_and_empty_while_typed_loading() {
    let mut port = base_port();
    port.dirs_loading = true;
    assert_eq!(directory_choices(&port, "", false), vec![("~".into(), "~".into())]);
    assert!(directory_choices(&port, "src", false).is_empty());

    port.dirs_loading = false;
    port.launch_dirs = vec![json!({"path": "/work/a", "label": "a"})];
    assert_eq!(directory_choices(&port, "a", false), vec![("/work/a".into(), "a".into())]);
}

#[test]
fn project_start_gates_mcp_servers_to_claude_and_resolves_past_session_titles() {
    let mut port = base_port();
    port.past = vec![json!({"session_id": "p1", "preview": "Refactor auth", "cwd": "/repo"})];
    port.can_resume = true;
    let state = StartState {
        backend: "claude".into(),
        mode: "resume".into(),
        past_session_id: "p1".into(),
        mcp_servers: vec!["github".into()],
        ..Default::default()
    };
    let vm = project_start(&port, &state);
    assert_eq!(vm.mcp_servers.len(), 2);
    assert!(vm.mcp_servers[0].on);
    assert!(!vm.mcp_servers[1].on);
    assert_eq!(vm.past_current, 0);
    assert_eq!(vm.past_sessions[0].title, "Refactor auth");
    assert!(vm.past_ready);

    let codex_state = StartState { backend: "codex".into(), mode: "fresh".into(), ..Default::default() };
    assert!(project_start(&port, &codex_state).mcp_servers.is_empty());
}

#[test]
fn project_instant_resolves_defaults_personas_and_short_directory() {
    let port = base_port();
    let vm = project_instant(&port, "", "opus", "", "~", "Ada");
    assert_eq!(vm.resolved_backend, "claude");
    assert_eq!(vm.backend_label, "Claude");
    assert_eq!(vm.resolved_directory, "/work/repo");
    assert_eq!(vm.directory_short, "repo");
    assert_eq!(vm.model_label, "Opus 4.6");
    assert_eq!(vm.personas, vec!["Auto", "Ada", "Zed"]);
    assert_eq!(vm.persona_index, 1);
}

#[test]
fn ready_to_launch_waits_for_catalog_only_on_antigravity_acp() {
    let mut port = base_port();
    port.catalog_pending = true;
    assert!(ready_to_launch(&port, "claude"));
    assert!(!ready_to_launch(&port, ANTIGRAVITY_ACP));
    port.catalog_pending = false;
    assert!(ready_to_launch(&port, ANTIGRAVITY_ACP));
}
