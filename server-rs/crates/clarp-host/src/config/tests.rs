use super::*;

fn parse(args: &[&str]) -> Result<Config, String> {
    Config::from_args(args.iter().map(|arg| (*arg).to_string()))
}

#[test]
fn a_host_has_peers_only_from_the_file_it_is_named() {
    assert_eq!(parse(&[]).unwrap().peers, None);
    assert_eq!(
        parse(&["--peers", "/fixture/peers.json"]).unwrap().peers,
        Some(PathBuf::from("/fixture/peers.json"))
    );
    assert!(parse(&["--peers"]).is_err());
}

#[test]
fn a_host_reads_the_owners_settings_only_from_the_folder_it_is_named() {
    assert_eq!(parse(&[]).unwrap().config_dir, None);
    assert_eq!(
        parse(&["--config", "/fixture/clarp-host"])
            .unwrap()
            .config_dir,
        Some(PathBuf::from("/fixture/clarp-host"))
    );
    assert!(parse(&["--config"]).is_err());
    // A process that names none (as a unit test does) reads no folder.
    assert_eq!(host_config_file(), None);
}

#[test]
fn a_path_that_is_being_typed_is_answered_with_the_directories_it_can_go_on_with() {
    let root = std::env::temp_dir().join(format!("clarp-dirs-{}", std::process::id()));
    let home = root.join("home");
    for name in [
        "projects/site",
        "projects/shop",
        "Pictures",
        ".hidden",
        "plans",
    ] {
        std::fs::create_dir_all(home.join(name)).unwrap();
    }
    std::fs::write(home.join("projects/notes.txt"), b"x").unwrap();
    std::fs::write(home.join("paper"), b"x").unwrap();
    let at = |path: &str| match path {
        "" => root.display().to_string(),
        path => root.join(path).display().to_string(),
    };
    let asked = |asked: &str| directories(asked, &home);
    // What the Python Host answers (run on the same tree with its own function).
    assert_eq!(asked(""), (at(""), vec![at("home")]));
    assert_eq!(asked("~"), (at(""), vec![at("home")]));
    let with_p = vec![at("home/Pictures"), at("home/plans"), at("home/projects")];
    assert_eq!(asked("~/p"), (at("home"), with_p));
    assert_eq!(asked("~/projects"), (at("home"), vec![at("home/projects")]));
    let in_projects = vec![at("home/projects/shop"), at("home/projects/site")];
    assert_eq!(
        asked(" ~/projects/s "),
        (at("home/projects"), in_projects.clone())
    );
    assert_eq!(
        asked("~/nothing/x"),
        (at("home/nothing"), Vec::<String>::new())
    );
    // The root is looked into itself: directories right under it, whichever a machine has.
    let (base, under_root) = asked("/");
    assert_eq!(base, "/");
    assert!(
        !under_root.is_empty() && under_root.len() <= 20,
        "{under_root:?}"
    );
    for path in &under_root {
        assert!(
            path.starts_with('/') && path.matches('/').count() == 1,
            "{path}"
        );
    }
    // A path that ends in a slash asks what is in the directory. (Until 16 Nov 2026 the
    // Python Host answered it with the directory itself: reference defect R22, fixed.)
    assert_eq!(
        asked("~/projects/"),
        (at("home/projects"), in_projects.clone())
    );
    assert_eq!(
        asked(&format!("{}/", at("home/projects"))),
        (at("home/projects"), in_projects)
    );
    let in_home = vec![at("home/Pictures"), at("home/plans"), at("home/projects")];
    assert_eq!(asked("~/"), (at("home"), in_home));
    // Only a path from the root is looked into: one that is not is completed by its last
    // name, among what is under the root, as on the Python Host.
    assert_eq!(asked("relative/"), ("/".to_string(), Vec::<String>::new()));
    assert_eq!(asked("./"), ("/".to_string(), Vec::<String>::new()));
    // The name of the account is what a phone's user leaves out: tried under the home.
    assert_eq!(
        typed_path("/home/projects/site", &home),
        home.join("projects/site")
    );
    assert_eq!(
        typed_path("/home/nothing/there", &home),
        PathBuf::from("/home/nothing/there")
    );
    assert_eq!(
        typed_path("relative/path/", &home),
        PathBuf::from("relative/path")
    );
    // Another user's home: looked into where this machine knows the user, and answered
    // with nothing where it does not (the Python Host since 16 Nov 2026).
    let nobody = "~nobody-of-that-name-here";
    assert_eq!(
        asked(&format!(" {nobody}/x ")),
        (format!("{nobody}/x"), Vec::<String>::new())
    );
    assert_eq!(asked(nobody), (nobody.to_string(), Vec::<String>::new()));
    assert_eq!(asked("~root").0, "/");
    assert!(asked("~root").1.contains(&"/root".to_string()));
    assert_eq!(asked("~root/").0, "/root");
    // No more than twenty.
    for count in 0..25 {
        std::fs::create_dir_all(home.join(format!("many/d{count:02}"))).unwrap();
    }
    let many = asked("~/many/");
    assert_eq!(many.1.len(), 20);
    assert_eq!(many.1.first(), Some(&at("home/many/d00")));
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn an_agent_works_where_it_was_asked_to_or_in_the_hosts_own_directory() {
    let root = std::env::temp_dir().join(format!("clarp-working-dir-{}", std::process::id()));
    let (home, own) = (root.join("home"), root.join("agents"));
    std::fs::create_dir_all(home.join("projects/site")).unwrap();
    std::fs::create_dir_all(&own).unwrap();
    let at = |asked: &str| working_dir(asked, &home, &own);
    assert_eq!(at("~"), home);
    assert_eq!(at(" ~/projects/site "), home.join("projects/site"));
    assert_eq!(at("~/projects//site"), home.join("projects//site"));
    assert_eq!(
        at(home.join("projects").to_str().unwrap()),
        home.join("projects")
    );
    // Nothing asked for, a directory that is not there, another user's home, a file.
    assert_eq!(at(""), own);
    assert_eq!(at("   "), own);
    assert_eq!(at("~/nothing-of-the-kind"), own);
    assert_eq!(at("/nothing/of/the/kind"), own);
    assert_eq!(at("~somebody"), own);
    std::fs::write(home.join("a-file"), b"x").unwrap();
    assert_eq!(at("~/a-file"), own);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_defaults_are_a_host_on_this_machine_with_sqlite_and_zstd() {
    let config = parse(&[]).unwrap();
    assert_eq!(config.listen.to_string(), "127.0.0.1:7690");
    assert_eq!(
        (config.engine.as_str(), config.codec.as_str()),
        ("sqlite", "zstd")
    );
    assert_eq!(config.launcher, "direct");
    assert_eq!(config.blobs, "files");
    assert!(config.data_dir.ends_with("clarp-host"));
    assert!(config.shim.ends_with("clarp-shim"));
}

#[test]
fn every_choice_is_a_word_on_the_command_line() {
    let config = parse(&[
        "--data",
        "/d",
        "--run",
        "/r",
        "--listen",
        "0.0.0.0:9",
        "--engine",
        "memory",
        "--codec",
        "none",
        "--launcher",
        "systemd",
        "--shim",
        "/s",
        "--name",
        "Test",
        "--cwd",
        "/w",
        "--keep-spools",
    ])
    .unwrap();
    assert_eq!(config.data_dir, PathBuf::from("/d"));
    assert_eq!(config.run_dir, PathBuf::from("/r"));
    assert_eq!(config.listen.port(), 9);
    assert_eq!(
        (config.engine.as_str(), config.codec.as_str()),
        ("memory", "none")
    );
    assert_eq!(config.launcher, "systemd");
    assert_eq!(config.shim, PathBuf::from("/s"));
    // What keeps its logs in memory keeps its files there, unless it is told otherwise.
    assert_eq!(config.blobs, "memory");
    assert_eq!(
        parse(&["--engine", "memory", "--blobs", "files"])
            .unwrap()
            .blobs,
        "files"
    );
    assert_eq!(parse(&["--blobs", "memory"]).unwrap().blobs, "memory");
    assert!(config.keep_spools);
    assert!(parse(&["--what"]).is_err());
    // The products' own times: as the Python Host has them, unless a test makes them
    // shorter; a time that is no number is refused in words.
    assert_eq!(
        (
            config.second_voice_hold_ms,
            config.phone_idle_ms,
            config.explain_within_ms
        ),
        (600_000, 30_000, 45_000)
    );
    let shorter = parse(&[
        "--second-voice-hold-ms",
        "3000",
        "--phone-idle-ms",
        "1500",
        "--explain-within-ms",
        "2000",
    ])
    .unwrap();
    assert_eq!(
        (
            shorter.second_voice_hold_ms,
            shorter.phone_idle_ms,
            shorter.explain_within_ms
        ),
        (3000, 1500, 2000)
    );
    for flag in [
        "--second-voice-hold-ms",
        "--phone-idle-ms",
        "--explain-within-ms",
    ] {
        let refused = parse(&[flag, "soon"]).err();
        assert_eq!(refused, Some(format!("{flag} needs a number")));
        assert!(parse(&[flag]).is_err());
    }
    assert!(parse(&["--data"]).is_err());
    assert!(parse(&["--listen", "nowhere"]).is_err());
    // A Host pushes nothing until it is given a relay, and only one it reaches over TLS
    // or on this machine.
    assert_eq!(config.push_relay, "");
    assert_eq!(
        parse(&["--push-relay", "https://relay.example/"])
            .unwrap()
            .push_relay,
        "https://relay.example"
    );
    assert!(parse(&["--push-relay", "http://127.0.0.1:9"]).is_ok());
    assert!(parse(&["--push-relay", "http://relay.example"]).is_err());
    // And it dials no relay for the phones until it is given the file that says so.
    assert_eq!(config.relay_config, None);
    assert_eq!(
        parse(&["--relay-config", "/c/config.toml"])
            .unwrap()
            .relay_config,
        Some(PathBuf::from("/c/config.toml"))
    );
}

#[test]
fn a_stand_in_is_kept_as_it_was_rebuilt_and_refused_without_its_address() {
    assert_eq!(stand_in("CLARP_X", "", Local::WEB), Ok(String::new()));
    assert_eq!(
        stand_in("CLARP_X", "HTTP://LOCALHOST:5000/b", Local::WEB),
        Ok("http://localhost:5000/b".to_string())
    );
    // A path with a dot segment is refused before anything is resolved (R139).
    assert!(stand_in("CLARP_X", "http://localhost:5000/a/../b", Local::WEB).is_err());
    assert_eq!(
        stand_in("CLARP_X", "ws://127.0.0.1:5000", Local::SOCKET),
        Ok("ws://127.0.0.1:5000".to_string())
    );
    let refused = stand_in("CLARP_X", "http://someone:hush@127.0.0.1:5000", Local::WEB);
    assert_eq!(
        refused,
        Err("CLARP_X: an address on this machine (http://127.0.0.1:PORT)".to_string())
    );
    let refused = stand_in("CLARP_Y", "ws://someone:hush@127.0.0.1:5000", Local::SOCKET);
    assert_eq!(
        refused,
        Err("CLARP_Y: a socket on this machine (ws://127.0.0.1:PORT)".to_string())
    );
}

#[test]
fn intentions_auto_capture_defaults_off_and_opts_in_via_flag_env_or_config() {
    assert!(!parse(&[]).unwrap().intentions_auto_capture);
    assert!(
        parse(&["--intentions-auto-capture"])
            .unwrap()
            .intentions_auto_capture
    );

    assert_eq!(parse_bool_env("1"), Some(true));
    assert_eq!(parse_bool_env("true"), Some(true));
    assert_eq!(parse_bool_env("Yes"), Some(true));
    assert_eq!(parse_bool_env("on"), Some(true));
    assert_eq!(parse_bool_env("0"), Some(false));
    assert_eq!(parse_bool_env("false"), Some(false));
    assert_eq!(parse_bool_env("no"), Some(false));
    assert_eq!(parse_bool_env("off"), Some(false));
    assert_eq!(parse_bool_env(""), None);
    assert_eq!(parse_bool_env("maybe"), None);

    let root = std::env::temp_dir().join(format!(
        "clarp-intentions-cfg-{}-{}",
        std::process::id(),
        crate::ids::hex(4)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let cfg = root.join(CONFIG_FILE);

    std::fs::write(&cfg, "[intentions]\nauto_capture = true\n").unwrap();
    assert!(
        parse(&["--config", root.to_str().unwrap()])
            .unwrap()
            .intentions_auto_capture
    );

    std::fs::write(&cfg, "[intentions]\nauto_capture = false\n").unwrap();
    assert!(
        !parse(&["--config", root.to_str().unwrap()])
            .unwrap()
            .intentions_auto_capture
    );
    assert!(
        parse(&[
            "--config",
            root.to_str().unwrap(),
            "--intentions-auto-capture"
        ])
        .unwrap()
        .intentions_auto_capture
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn modules_config_reads_toml_and_cli_preset_and_defaults_to_full() {
    let default_cfg = parse(&[]).unwrap();
    assert_eq!(default_cfg.modules.preset(), crate::modules::Preset::Full);
    assert_eq!(default_cfg.modules.manifest().len(), 19);

    let standard_cli = parse(&["--modules-preset", "standard"]).unwrap();
    assert_eq!(
        standard_cli.modules.manifest(),
        vec!["chats", "core", "notifications", "settings", "updates"]
    );
    assert!(parse(&["--modules-preset", "unknown"]).is_err());

    let root = std::env::temp_dir().join(format!(
        "clarp-modules-cfg-{}-{}",
        std::process::id(),
        crate::ids::hex(4)
    ));
    std::fs::create_dir_all(&root).unwrap();
    let cfg = root.join(CONFIG_FILE);
    std::fs::write(
        &cfg,
        "[modules]\npreset = \"standard\"\nenable = [\"goals\"]\ndisable = [\"updates\", \"core\"]\nsearch = false\n",
    )
    .unwrap();
    let from_file = parse(&["--config", root.to_str().unwrap()]).unwrap();
    assert_eq!(
        from_file.modules.manifest(),
        vec!["chats", "core", "goals", "notifications", "settings"]
    );
    assert!(!from_file.modules.search_enabled());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn org_flag_accepts_https_or_loopback_and_rejects_plain_remote_http() {
    assert_eq!(parse(&[]).unwrap().org_url, None);
    assert_eq!(
        parse(&["--org", "https://org.example.com/"])
            .unwrap()
            .org_url,
        Some("https://org.example.com".to_string())
    );
    assert_eq!(
        parse(&["--org", "http://127.0.0.1:8787/"]).unwrap().org_url,
        Some("http://127.0.0.1:8787".to_string())
    );
    assert!(parse(&["--org", "http://org.example.com"]).is_err());
}
