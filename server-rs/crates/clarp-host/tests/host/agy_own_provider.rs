//! An `agy-acp` agent bound to an isolated Antigravity profile and provider of its own
//! (feature `agy_own_provider`): isolated `--gemini-dir`, `--app-data-dir`, `--disable-telemetry`,
//! validated `provider.toml` and ADC credentials, fail-closed `provider_mismatch` with zero
//! fallback to personal `~/.gemini`, and full `bound_privacy` enforcement.

use super::*;

fn agy_profile(place: &Place, name: &str, provider: &str, adc_json: Option<&str>) -> PathBuf {
    let dir = place.root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("provider.toml"),
        format!(
            "provider = \"{provider}\"\n\
             auth_mode = \"adc\"\n\
             gcp_project = \"demo-eu-project\"\n\
             gcp_location = \"eu\"\n\
             disable_telemetry = true\n"
        ),
    )
    .unwrap();
    if let Some(adc) = adc_json {
        std::fs::write(dir.join("adc.json"), adc).unwrap();
    }
    dir
}

fn row_of(host: &Host, session: &str) -> Value {
    host.get("/agents/snapshot")["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session"] == session)
        .cloned()
        .unwrap_or_else(|| panic!("{session} is not in the snapshot"))
}

fn launches(place: &Place) -> Vec<Value> {
    std::fs::read_to_string(place.root.join("argv"))
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn mismatched(heard: &Arc<Mutex<Vec<Value>>>, session: &str) -> usize {
    heard
        .lock()
        .unwrap()
        .iter()
        .filter(|event| {
            event["type"] == "agent-state"
                && event["session"] == session
                && event["detail"]["reason"] == "provider_mismatch"
        })
        .count()
}

fn read_as(host: &Host, headers: &[(&str, &str)], path: &str) -> (u16, Value) {
    let answered = fetch(host, &host.token, "GET", path, headers, b"");
    let body = serde_json::from_slice(&answered.body).unwrap_or(Value::Null);
    (answered.status, body)
}

fn admin_tool(host: &Host, dir: &std::path::Path, args: &[&str]) -> (i32, String, String) {
    let mut command = sealed_command(dir, env!("CARGO_BIN_EXE_clarp-host"));
    command
        .arg("tool")
        .args(args)
        .current_dir(dir)
        .env("CLARP_HOST_ADDR", &host.address)
        .env("CLARP_HOST_TOKEN", &host.token)
        .env_remove("CLARP_TOOL_TOKEN")
        .env_remove("CLARP_PROVIDER_TURN")
        .env_remove("CLARP_SESSION")
        .env_remove("CLAUDE_PWA_SESSION");
    let out = command.ended();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn bound_agy_acp_launches_isolated_and_fails_closed_on_invalid_provider_config() {
    let place = Place::new("agy-own-provider");
    let agy = place.root.join("agy");
    program(&agy, agy_acp::FAKE);
    let world = [
        ("HOME", place.root.to_str().unwrap()),
        ("CLARP_AGY_PROGRAM", agy.to_str().unwrap()),
        ("GEMINI_API_KEY", "stray-host-key"),
        ("CLARP_AGY_ACP_PROFILE", "/stray/host/profile"),
    ];
    let host = place.start_in("", &[], &world);
    let heard = host.listen();

    // Server-info advertises agy_own_provider.
    let info = host.get("/server-info");
    assert_eq!(info["contract"]["features"]["agy_own_provider"], 230, "{info}");

    // Validation on creation: half binding, wrong backend, non-existent dir, mixed Codex+AGY.
    let (status, said) = host.ask(
        "POST",
        "/agents",
        Some(&json!({"name": "Half", "backend": "agy-acp", "agy_provider": "vertex-eu"})),
    );
    assert_eq!(status, 400, "{said}");
    assert_eq!(said["error"], "invalid_agy_provider", "{said}");

    let (status, said) = host.ask(
        "POST",
        "/agents",
        Some(&json!({
            "name": "WrongTool", "backend": "claude",
            "agy_home": place.root, "agy_provider": "vertex-eu"
        })),
    );
    assert_eq!(status, 400, "{said}");
    assert_eq!(said["error"], "invalid_agy_provider", "{said}");

    let (status, said) = host.ask(
        "POST",
        "/agents",
        Some(&json!({
            "name": "MissingDir", "backend": "agy-acp",
            "agy_home": place.root.join("no-such-dir"), "agy_provider": "vertex-eu"
        })),
    );
    assert_eq!(status, 400, "{said}");
    assert_eq!(said["error"], "invalid_agy_provider", "{said}");

    // 1. Valid bound agy-acp agent launches with isolated dirs, telemetry off, and ADC env.
    let profile_dir = agy_profile(
        &place,
        "eu-profile",
        "vertex-eu",
        Some(r#"{"type":"authorized_user","client_id":"eu-demo"}"#),
    );
    let made = host.post(
        "/agents",
        json!({
            "name": "Ada",
            "backend": "agy-acp",
            "agy_home": profile_dir,
            "agy_provider": "vertex-eu",
        }),
    );
    let ada = made["session"].as_str().unwrap().to_string();
    let row = row_of(&host, &ada);
    assert_eq!(row["agy_home"], json!(profile_dir), "{row}");
    assert_eq!(row["agy_provider"], "vertex-eu", "{row}");
    assert_eq!(row["cloud_speech"], false, "{row}");

    host.send(&ada, "hello isolated eu", "u-ada-1");
    wait_for("bound agy turn to finish", || host.state(&ada) == "done");
    assert_eq!(
        host.conversation(&ada).last().unwrap(),
        &("assistant".to_string(), "Hello".to_string())
    );
    let seen = launches(&place);
    assert_eq!(seen.len(), 1, "{seen:?}");
    let argv: Vec<&str> = seen[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let home_str = profile_dir.display().to_string();
    let app_data_str = profile_dir.join("antigravity-cli").display().to_string();
    assert!(
        argv.windows(2).any(|w| w == ["--gemini-dir", home_str.as_str()]),
        "{argv:?}"
    );
    assert!(
        argv.windows(2)
            .any(|w| w == ["--app-data-dir", app_data_str.as_str()]),
        "{argv:?}"
    );
    assert!(argv.contains(&"--disable-telemetry"), "{argv:?}");
    assert_eq!(seen[0]["env"]["GEMINI_API_KEY"], Value::Null);
    assert_eq!(seen[0]["env"]["CLARP_AGY_ACP_PROFILE"], Value::Null);
    assert_eq!(seen[0]["env"]["AGY_ADC_AUTH"], "true");
    assert_eq!(
        seen[0]["env"]["GOOGLE_APPLICATION_CREDENTIALS"],
        profile_dir.join("adc.json").display().to_string()
    );
    assert_eq!(seen[0]["env"]["GOOGLE_CLOUD_QUOTA_PROJECT"], "demo-eu-project");
    assert_eq!(seen[0]["env"]["GOOGLE_CLOUD_PROJECT"], "demo-eu-project");
    assert_eq!(seen[0]["env"]["GOOGLE_CLOUD_LOCATION"], "eu");

    // Conversation db was created inside the bound profile, not in personal HOME/.gemini.
    assert!(
        profile_dir
            .join("antigravity-cli/conversations/conv-new.db")
            .exists()
    );
    assert!(
        !place
            .root
            .join(".gemini/antigravity-cli/conversations/conv-new.db")
            .exists()
    );

    // 2. Fail-closed provider_mismatch when provider.toml or adc.json is missing/corrupt/mismatched.
    let bad_dir = place.root.join("bad-profile");
    std::fs::create_dir_all(&bad_dir).unwrap();
    let bad_made = host.post(
        "/agents",
        json!({
            "name": "Bryn",
            "backend": "agy-acp",
            "agy_home": bad_dir,
            "agy_provider": "vertex-eu",
        }),
    );
    let bryn = bad_made["session"].as_str().unwrap().to_string();

    // Missing provider.toml -> provider_mismatch, zero agy spawns.
    let before_launches = launches(&place).len();
    host.send(&bryn, "should fail closed", "u-bryn-1");
    wait_for("missing provider.toml to fail as provider_mismatch", || {
        mismatched(&heard, &bryn) >= 1
    });
    assert_eq!(
        launches(&place).len(),
        before_launches,
        "agy must never spawn when provider.toml is missing"
    );

    // Corrupt adc.json -> provider_mismatch, zero agy spawns.
    std::fs::write(
        bad_dir.join("provider.toml"),
        "provider = \"vertex-eu\"\nauth_mode = \"adc\"\ngcp_project = \"p\"\ngcp_location = \"eu\"\n",
    )
    .unwrap();
    std::fs::write(bad_dir.join("adc.json"), "not valid json").unwrap();
    host.send(&bryn, "still fail closed", "u-bryn-2");
    wait_for("corrupt adc.json to fail as provider_mismatch", || {
        mismatched(&heard, &bryn) >= 2
    });
    assert_eq!(
        launches(&place).len(),
        before_launches,
        "agy must never spawn when adc.json is corrupt"
    );

    // Mismatched provider name -> provider_mismatch, zero agy spawns.
    std::fs::write(bad_dir.join("adc.json"), r#"{"type":"authorized_user"}"#).unwrap();
    std::fs::write(
        bad_dir.join("provider.toml"),
        "provider = \"wrong-name\"\nauth_mode = \"adc\"\ngcp_project = \"p\"\ngcp_location = \"eu\"\n",
    )
    .unwrap();
    host.send(&bryn, "mismatched provider", "u-bryn-3");
    wait_for("mismatched provider to fail as provider_mismatch", || {
        mismatched(&heard, &bryn) >= 3
    });
    assert_eq!(launches(&place).len(), before_launches);

    // Fixing provider.toml lets the next turn succeed.
    std::fs::write(
        bad_dir.join("provider.toml"),
        "provider = \"vertex-eu\"\nauth_mode = \"adc\"\ngcp_project = \"p\"\ngcp_location = \"eu\"\n",
    )
    .unwrap();
    host.send(&bryn, "now valid", "u-bryn-4");
    wait_for("fixed bound agy turn to finish", || {
        host.state(&bryn) == "done" && launches(&place).len() == before_launches + 1
    });
}

#[test]
fn bound_agy_acp_enforces_bound_privacy_helper_inheritance_and_transit_refusal() {
    let place = Place::new("agy-own-privacy");
    let agy = place.root.join("agy");
    program(&agy, agy_acp::FAKE);
    let world = [
        ("HOME", place.root.to_str().unwrap()),
        ("CLARP_AGY_PROGRAM", agy.to_str().unwrap()),
    ];
    let host = place.start_in("owner-secret", &[], &world);

    let profile_dir = agy_profile(
        &place,
        "eu-privacy",
        "vertex-eu",
        Some(r#"{"type":"authorized_user"}"#),
    );
    let ada = host.post(
        "/agents",
        json!({
            "name": "Ada",
            "backend": "agy-acp",
            "agy_home": profile_dir,
            "agy_provider": "vertex-eu",
        }),
    )["session"]
        .as_str()
        .unwrap()
        .to_string();
    let open = host.new_agent("Ben");

    let secret_phrase = "euperimetersecret9471";
    host.send(&ada, secret_phrase, "u-ada-secret");
    host.send(&open, "hello from ben", "u-ben-1");
    wait_for("bound agy secret turn to finish", || host.state(&ada) == "done");
    wait_for("open agent turn to finish", || host.state(&open) == "done");

    let ben_id = bound_privacy::agent_id(&host, &open);
    let ben_turn = bound_privacy::first_turn_token(&place, &ben_id);
    let as_ben = [("X-Clarp-Turn", ben_turn.as_str())];

    // Another agent cannot read bound agent's log (403 bound_conversation).
    let (status, said) = read_as(&host, &as_ben, &format!("/log?session={ada}"));
    assert_eq!(status, 403, "{said}");
    assert_eq!(said["error"], "bound_conversation", "{said}");

    // Search excludes bound agent's words for another agent, while owner finds them.
    wait_for("search index to index bound agy message", || {
        let (_, owner_search) = read_as(&host, &[], &format!("/search?q={secret_phrase}"));
        owner_search["partial"] == false
            && owner_search["hits"]
                .as_array()
                .is_some_and(|hits| hits.iter().any(|hit| hit["session"] == ada))
    });
    let (_, ben_search) = read_as(&host, &as_ben, &format!("/search?q={secret_phrase}"));
    assert!(
        ben_search["hits"].as_array().unwrap().is_empty(),
        "unbound agent must not find bound agy words in search: {ben_search}"
    );

    // Snapshot blanks bound agent's words for another agent while preserving agy_provider.
    let (_, ben_snap) = read_as(&host, &as_ben, "/agents/snapshot");
    let ada_row = ben_snap["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session"] == ada)
        .unwrap();
    assert_eq!(ada_row["words_withheld"], true, "{ada_row}");
    assert_eq!(ada_row["last_message"], "", "{ada_row}");
    assert_eq!(ada_row["agy_provider"], "vertex-eu", "{ada_row}");

    // Helper with mismatched backend is refused (409 own_provider).
    let (status, said) = host.ask(
        "POST",
        "/agents",
        Some(&json!({
            "name": "BadHelper",
            "parent": ada,
            "role": "helper",
            "backend": "claude",
        })),
    );
    assert_eq!(status, 409, "{said}");
    assert_eq!(said["error"], "own_provider", "{said}");

    // Helper with matching backend agy-acp inherits binding and can read parent's log!
    let helper = host.post(
        "/agents",
        json!({
            "name": "EuHelper",
            "parent": ada,
            "role": "helper",
            "backend": "agy-acp",
        }),
    )["session"]
        .as_str()
        .unwrap()
        .to_string();
    let helper_row = row_of(&host, &helper);
    assert_eq!(helper_row["agy_home"], json!(profile_dir), "{helper_row}");
    assert_eq!(helper_row["agy_provider"], "vertex-eu", "{helper_row}");
    assert_eq!(helper_row["cloud_speech"], false, "{helper_row}");
    host.send(&helper, "hello from eu helper", "u-helper-1");
    wait_for("bound agy helper turn to finish", || {
        host.state(&helper) == "done"
    });
    let helper_id = bound_privacy::agent_id(&host, &helper);
    let helper_turn = bound_privacy::first_turn_token(&place, &helper_id);
    let (status, log) = read_as(
        &host,
        &[("X-Clarp-Turn", helper_turn.as_str())],
        &format!("/log?session={ada}"),
    );
    assert_eq!(status, 200, "bound agy helper must read its parent: {log}");

    // Explicit --reader lets Ben read Ada's log.
    let granted = host.post(
        "/agent-provider",
        json!({"session": ada, "add_readers": [open]}),
    );
    assert_eq!(granted["readers"], json!([open]), "{granted}");
    let (status, log) = read_as(&host, &as_ben, &format!("/log?session={ada}"));
    assert_eq!(status, 200, "explicit reader must read bound agy: {log}");

    // Transit to another backend is refused while bound (409 own_provider).
    let (status, said) = host.ask(
        "POST",
        "/agent-transit",
        Some(&json!({"session": ada, "backend": "claude", "model": ""})),
    );
    assert_eq!(status, 409, "{said}");
    assert_eq!(said["error"], "own_provider", "{said}");

    // Clearing the binding via clarp-admin agent provider --clear unbinds cleanly, and
    // clarp-admin agent create --agy-home --agy-provider creates a bound agy-acp agent.
    let (code, out, err) = admin_tool(
        &host,
        &place.root,
        &[
            "clarp-admin",
            "agent",
            "provider",
            "--session",
            &ada,
            "--clear",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let cleared: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(cleared["agy_home"], "", "{cleared}");
    assert_eq!(cleared["agy_provider"], "", "{cleared}");
    assert_eq!(cleared["cloud_speech"], true, "{cleared}");

    let (code, out, err) = admin_tool(
        &host,
        &place.root,
        &[
            "clarp-admin",
            "agent",
            "create",
            "CliEu",
            "--backend",
            "agy-acp",
            "--agy-home",
            "eu-privacy",
            "--agy-provider",
            "vertex-eu",
        ],
    );
    assert_eq!(code, 0, "{err}");
    let created: Value = serde_json::from_str(&out).unwrap();
    let cli_session = created["session"].as_str().unwrap();
    let cli_row = row_of(&host, cli_session);
    assert_eq!(cli_row["agy_home"], json!(profile_dir), "{cli_row}");
    assert_eq!(cli_row["agy_provider"], "vertex-eu", "{cli_row}");
    assert_eq!(cli_row["cloud_speech"], false, "{cli_row}");
}
