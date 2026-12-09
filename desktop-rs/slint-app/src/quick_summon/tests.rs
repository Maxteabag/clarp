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
