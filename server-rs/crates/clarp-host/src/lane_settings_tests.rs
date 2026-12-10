use super::*;

fn change(pairs: &[(&'static str, toml_edit::Value)]) -> Change {
    pairs.to_vec()
}

const FILE: &str = "# Written by install-host.\n\
    codex_chat_lane = true   # on since the first week\n\
    codex_lane_most = 8\n\
    \n\
    [server]\n\
    kind = \"clarp-host\"\n\
    auth_token = \"secret\"\n\
    \n\
    # the agents' own\n\
    [agents]\n\
    codex_reset_max_per_day = 2\n";

#[test]
fn a_change_keeps_every_other_byte_and_the_comment_beside_its_value() {
    let text = changed(
        FILE,
        &change(&[
            ("codex_chat_lane", false.into()),
            ("codex_lane_most", 12i64.into()),
        ]),
    )
    .unwrap();
    assert_eq!(
        text,
        FILE.replace("= true   #", "= false   #")
            .replace("codex_lane_most = 8", "codex_lane_most = 12")
    );
}

#[test]
fn a_new_key_is_a_top_level_key_the_host_reads() {
    let text = changed(
        FILE,
        &change(&[
            ("claude_chat_lane", true.into()),
            ("lane_memory_mb", 3000i64.into()),
        ]),
    )
    .unwrap();
    let read: toml::Table = text.parse().unwrap();
    let settings = Settings::of(Some(&read));
    assert!(settings.chat(Tool::Claude) && settings.chat(Tool::Codex));
    assert_eq!(settings.budget, 3000 * MIB);
    assert_eq!(read["server"]["auth_token"].as_str(), Some("secret"));
    assert_eq!(
        read["agents"]["codex_reset_max_per_day"].as_integer(),
        Some(2)
    );
    // Everything that was there is there, in its place.
    let kept: Vec<&str> = text
        .lines()
        .filter(|line| {
            !line.starts_with("claude_chat_lane") && !line.starts_with("lane_memory_mb")
        })
        .collect();
    assert_eq!(kept, FILE.lines().collect::<Vec<_>>());
    assert!(text.find("lane_memory_mb").unwrap() < text.find("[server]").unwrap());
}

#[test]
fn the_muse_switch_is_read_asked_and_written_as_the_other_tools_are() {
    // Issue 762: Muse's lane is switched from the same screen, by the same key rules.
    let wanted = asked(br#"{"muse_chat_lane": true}"#).unwrap();
    let text = changed(FILE, &change_of(FILE, &wanted).unwrap()).unwrap();
    let read: toml::Table = text.parse().unwrap();
    let settings = Settings::of(Some(&read));
    assert!(settings.chat(Tool::Muse) && settings.chat(Tool::Codex));
    assert!(!settings.chat(Tool::Claude));
    assert!(text.find("muse_chat_lane = true").unwrap() < text.find("[server]").unwrap());
    let answer = told(&settings, &Holding::default(), None, &Counted::default());
    assert_eq!(answer["muse_chat_lane"], true);
    assert_eq!(
        answer["held"]["tools"]["muse"],
        json!({"lanes": 0, "busy": 0, "memory_mb": 0})
    );
    let error = asked(br#"{"muse_chat_lane": "on"}"#).unwrap_err();
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    assert_eq!(error.message(), "muse_chat_lane must be true or false");
}

#[test]
fn a_file_that_is_no_toml_or_holds_a_table_under_the_key_is_not_written_over() {
    assert!(matches!(
        changed(
            "this is = = not toml",
            &change(&[("codex_lane_most", 3i64.into())])
        ),
        Err(Unwritten::NotToml)
    ));
    assert!(matches!(
        changed(
            "[codex_lane_most]\na = 1\n",
            &change(&[("codex_lane_most", 3i64.into())])
        ),
        Err(Unwritten::NotAValue("codex_lane_most"))
    ));
}

#[test]
fn a_file_is_written_whole_with_its_permissions() {
    let dir = std::env::temp_dir().join(format!("lane-settings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, FILE).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(write(&path, &[Wanted::Limit(&LIMITS[0], 4)]).unwrap());
    let text = std::fs::read_to_string(&path).unwrap();
    // The count set is the owner's choice of fixed limits (issue 792): `lane_limits` is added
    // among the top-level keys, and every other byte of the file, comments included, is kept.
    let without: String = text
        .lines()
        .filter(|line| !line.starts_with("lane_limits"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_eq!(
        without,
        FILE.replace("codex_lane_most = 8", "codex_lane_most = 4")
    );
    assert!(text.find("lane_limits = \"fixed\"").unwrap() < text.find("[server]").unwrap());
    let read: toml::Table = text.parse().unwrap();
    assert_eq!(Settings::of(Some(&read)).mode, Mode::Fixed);
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // Nothing is left beside it.
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    // A file that is not there is made, private.
    let fresh = dir.join("fresh").join("config.toml");
    assert!(write(&fresh, &[Wanted::Switch(Tool::Claude, true)]).unwrap());
    assert_eq!(
        std::fs::read_to_string(&fresh).unwrap(),
        "claude_chat_lane = true\n"
    );
    let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn values_of_the_wrong_kind_are_refused() {
    for (body, words) in [
        (
            json!({"idle_minutes": 1.5}),
            "idle_minutes must be a whole number",
        ),
        (json!({"most": "8"}), "most must be a whole number"),
        (
            json!({"claude_chat_lane": "yes"}),
            "claude_chat_lane must be true or false",
        ),
        (json!([1]), "the body must be a JSON object"),
    ] {
        let error = asked(body.to_string().as_bytes()).unwrap_err();
        assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(error.message(), words, "{body}");
    }
    let error = asked(br#"{"held": {}}"#).unwrap_err();
    assert!(
        error
            .message()
            .starts_with("name one of codex_chat_lane, claude_chat_lane")
    );
}

/// The keys a request changes, against the file `text`.
fn keys_changed(text: &str, body: Value) -> Result<Vec<&'static str>, Unwritten> {
    let wanted = asked(body.to_string().as_bytes()).unwrap();
    Ok(change_of(text, &wanted)?
        .into_iter()
        .map(|(key, _)| key)
        .collect())
}

#[test]
fn a_value_that_changes_must_be_within_its_range() {
    for (body, name) in [
        (json!({"most": 0}), "most"),
        (json!({"most": 33}), "most"),
        (json!({"memory_mb": 255}), "memory_mb"),
        (json!({"memory_mb": 16_385}), "memory_mb"),
        (json!({"idle_minutes": 241}), "idle_minutes"),
        // One value out of range keeps the right one beside it from being written too.
        (
            json!({"claude_chat_lane": true, "idle_minutes": 0}),
            "idle_minutes",
        ),
    ] {
        match keys_changed(FILE, body.clone()) {
            Err(Unwritten::OutOfRange(limit)) => assert_eq!(limit.name, name, "{body}"),
            other => panic!("{body}: {other:?}"),
        }
    }
    assert_eq!(
        keys_changed(
            FILE,
            json!({"most": 32, "memory_mb": 256, "idle_minutes": 240})
        )
        .unwrap(),
        [
            "codex_lane_most",
            "lane_memory_mb",
            "codex_lane_idle_minutes",
            "lane_limits"
        ]
    );
}

#[test]
fn what_an_app_read_can_be_sent_back_and_only_what_changed_is_written() {
    // Set by hand outside the range an app may set: read as it is used, and sent back with
    // one switch changed, only the switch is written.
    let by_hand = "codex_lane_most = 64\n[server]\nkind = \"clarp-host\"\n";
    let read = told(
        &Settings::of(Some(&by_hand.parse().unwrap())),
        &Holding::default(),
        None,
        &Counted::default(),
    );
    assert_eq!(read["most"], 64);
    let mut sent = read.clone();
    sent["claude_chat_lane"] = json!(true);
    assert_eq!(keys_changed(by_hand, sent).unwrap(), ["claude_chat_lane"]);
    // Sent back as it was read, nothing changes, and no default is pinned into the file.
    assert!(keys_changed(by_hand, read).unwrap().is_empty());
    assert!(
        keys_changed("", json!({"memory_mb": 2200, "most": 8}))
            .unwrap()
            .is_empty()
    );
    let dir = std::env::temp_dir().join(format!("lane-sent-back-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, by_hand).unwrap();
    let wanted = asked(br#"{"most": 64, "idle_minutes": 15}"#).unwrap();
    assert!(!write(&path, &wanted).unwrap(), "nothing was written");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), by_hand);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_answer_names_each_tool_and_counts_what_the_lanes_hold() {
    let read: toml::Table = "claude_chat_lane = true\ncodex_lane_most = 5\n"
        .parse()
        .unwrap();
    let holding = Holding {
        tools: [
            lane::Held {
                lanes: 2,
                busy: 1,
                bytes: 300 * MIB,
            },
            lane::Held::default(),
            lane::Held::default(),
            lane::Held::default(),
        ],
        unanswered: 1,
    };
    // A machine of 10,000 MiB with 3,000 free: auto keeps 2,000 (20%) free of new lanes.
    let memory = Memory {
        available: 3_000 * MIB,
        total: 10_000 * MIB,
    };
    let answer = told(
        &Settings::of(Some(&read)),
        &holding,
        Some(memory),
        &Counted::default(),
    );
    assert_eq!(
        answer,
        json!({
            "codex_chat_lane": false,
            "claude_chat_lane": true,
            "muse_chat_lane": false,
            "opencode_chat_lane": false,
            "limits": "auto",
            "most": 5,
            "memory_mb": 2200,
            "idle_minutes": 15,
            "reserve_percent": 20,
            "ceiling": 24,
            "ranges": {
                "most": {"min": 1, "max": 32},
                "memory_mb": {"min": 256, "max": 16384},
                "idle_minutes": {"min": 1, "max": 240},
                "reserve_percent": {"min": 5, "max": 50},
                "ceiling": {"min": 1, "max": 64},
            },
            "held": {
                "lanes": 2,
                "memory_mb": 300,
                "unanswered": 1,
                "tools": {
                    "codex": {"lanes": 2, "busy": 1, "memory_mb": 300},
                    "claude": {"lanes": 0, "busy": 0, "memory_mb": 0},
                    "muse": {"lanes": 0, "busy": 0, "memory_mb": 0},
                    "opencode": {"lanes": 0, "busy": 0, "memory_mb": 0},
                },
                "available_mb": 3000,
                "reserve_mb": 2000,
                "room_mb": 1000,
            },
            "live": {
                "lanes": 2,
                "busy": 1,
                "idle": 1,
                "tools": {
                    "codex": {"lanes": 2, "busy": 1, "idle": 1},
                    "claude": {"lanes": 0, "busy": 0, "idle": 0},
                    "muse": {"lanes": 0, "busy": 0, "idle": 0},
                    "opencode": {"lanes": 0, "busy": 0, "idle": 0},
                },
            },
            "cold_starts_last_hour": {"total": 0, "tools": {}},
        })
    );
    // Where the machine's memory cannot be read, the Host says so by nothing.
    let answer = told(
        &Settings::of(Some(&read)),
        &holding,
        None,
        &Counted::default(),
    );
    assert_eq!(answer["held"]["available_mb"], Value::Null);
    assert_eq!(answer["held"]["room_mb"], Value::Null);
}

#[test]
fn the_limits_are_set_auto_or_fixed_by_name_and_only_a_change_is_written() {
    assert_eq!(
        keys_changed(FILE, json!({"limits": "fixed"})).unwrap(),
        ["lane_limits"]
    );
    assert!(
        keys_changed(FILE, json!({"limits": "auto"}))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        keys_changed(FILE, json!({"reserve_percent": 25, "ceiling": 16})).unwrap(),
        ["lane_reserve_percent"]
    );
    // The ceiling bounds nothing: a request that sets it, in range or not, changes nothing.
    assert!(
        keys_changed(FILE, json!({"ceiling": 65}))
            .unwrap()
            .is_empty()
    );
    assert!(
        keys_changed(FILE, json!({"ceiling": 3}))
            .unwrap()
            .is_empty()
    );
    for (body, name) in [
        (json!({"reserve_percent": 4}), "reserve_percent"),
        (json!({"reserve_percent": 51}), "reserve_percent"),
    ] {
        match keys_changed(FILE, body.clone()) {
            Err(Unwritten::OutOfRange(limit)) => assert_eq!(limit.name, name, "{body}"),
            other => panic!("{body}: {other:?}"),
        }
    }
    for body in [json!({"limits": "dynamic"}), json!({"limits": 1})] {
        let error = asked(body.to_string().as_bytes()).unwrap_err();
        assert_eq!(error.status(), StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(error.message(), "limits must be \"auto\" or \"fixed\"");
    }
    // A count or a budget set from any app, an old one too, is the owner's choice of fixed
    // limits; naming the mode as well says which, and a value that does not change is no choice.
    assert_eq!(
        keys_changed(FILE, json!({"most": 4})).unwrap(),
        ["codex_lane_most", "lane_limits"]
    );
    assert_eq!(
        keys_changed(FILE, json!({"memory_mb": 3000})).unwrap(),
        ["lane_memory_mb", "lane_limits"]
    );
    assert_eq!(
        keys_changed(FILE, json!({"most": 4, "limits": "auto"})).unwrap(),
        ["codex_lane_most"]
    );
    assert!(keys_changed(FILE, json!({"most": 8})).unwrap().is_empty());
    let fixed = "lane_limits = \"fixed\"\ncodex_lane_most = 8\n";
    assert_eq!(
        keys_changed(fixed, json!({"most": 4})).unwrap(),
        ["codex_lane_most"]
    );
    let text = changed(FILE, &change(&[("lane_limits", "fixed".into())])).unwrap();
    let read: toml::Table = text.parse().unwrap();
    assert_eq!(Settings::of(Some(&read)).mode, Mode::Fixed);
}

#[test]
fn the_answer_counts_the_cold_starts_of_the_last_hour_and_says_nothing_of_pressure() {
    let cold = Counted {
        total: 3,
        tools: [("claude".to_owned(), 2), ("scripted".to_owned(), 1)].into(),
    };
    let answer = told(&Settings::of(None), &Holding::default(), None, &cold);
    assert_eq!(
        answer["cold_starts_last_hour"],
        json!({"total": 3, "tools": {"claude": 2, "scripted": 1}})
    );
    // No turn waits for the machine's pressure (the owner, 25 Nov 2026): nothing of it is told.
    for gone in ["pressure", "held_for_pressure", "pressure_io_percent"] {
        assert!(answer.get(gone).is_none(), "{gone}: {answer}");
    }
}

#[test]
fn the_old_pressure_thresholds_are_no_settings() {
    // An app built when the Host held turns for the machine's pressure may send its
    // thresholds: alone they name no setting, as any unknown key, and beside a setting they
    // are passed over and nothing of them is written.
    let alone = asked(
        br#"{"pressure_io_percent": 40, "pressure_cpu_percent": 60,
             "pressure_memory_percent": 5}"#,
    )
    .unwrap_err();
    assert_eq!(alone.status(), StatusCode::BAD_REQUEST);
    assert!(alone.message().starts_with("name one of codex_chat_lane"));
    assert_eq!(
        keys_changed(
            FILE,
            json!({"pressure_io_percent": 40, "claude_chat_lane": true})
        )
        .unwrap(),
        ["claude_chat_lane"]
    );
}
