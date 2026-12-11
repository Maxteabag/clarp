use super::*;

const ORG_ACTIVE: &str = "00000000-0000-4000-8000-000000000010";
const ORG_SAVED: &str = "00000000-0000-4000-8000-000000000011";
const ORG_DUE: &str = "00000000-0000-4000-8000-000000000012";

fn setup_default_profiles_dir(place: &Place) {
    std::fs::create_dir_all(sealed::home(&place.root).join(".claude/profiles")).unwrap();
}

#[test]
fn auto_repair_auth_repairs_inactive_eligible_profiles_and_refreshes_seats() {
    let place = Place::new("hotseat-auto-repair-on");
    setup_default_profiles_dir(&place);

    let repaired_flag = place.root.join("repaired.flag");
    let calls_log = place.root.join("claude-login-calls.log");
    let hotseat = place.root.join("hotseat");
    let claude_login = place.root.join("claude-login");

    program(
        &hotseat,
        &format!(
            r#"#!/bin/sh
case "$1" in
list)
  if [ -f "{repaired}" ]; then
    printf '%s\n' '{{"accounts":[{{"alias":"active-seat","email":"active@example.invalid","org_uuid":"{org_active}","is_active":true,"signin_due_soon":true,"signin_days_left":-1.0,"usage":{{"status":"allowed","available":true,"limited":false,"used_5h":0.15,"used_7d":0.2}}}},{{"alias":"copy-of-active","email":"ACTIVE@example.invalid","org_uuid":"{org_active}","is_active":false,"error_code":"auth_error","error":"Access token expired","usage":null}},{{"alias":"saved-expired","email":"expired@example.invalid","org_uuid":"{org_saved}","is_active":false,"error":null,"error_code":null,"signin_due_soon":false,"signin_days_left":29.5,"usage":{{"status":"allowed","available":true,"limited":false,"used_5h":0.1,"used_7d":0.1,"blocked_models":[],"scoped":[]}}}}]}}'
  else
    printf '%s\n' '{{"accounts":[{{"alias":"active-seat","email":"active@example.invalid","org_uuid":"{org_active}","is_active":true,"signin_due_soon":true,"signin_days_left":-1.0,"usage":{{"status":"allowed","available":true,"limited":false,"used_5h":0.15,"used_7d":0.2}}}},{{"alias":"copy-of-active","email":"ACTIVE@example.invalid","org_uuid":"{org_active}","is_active":false,"error_code":"auth_error","error":"Access token expired","usage":null}},{{"alias":"saved-expired","email":"expired@example.invalid","org_uuid":"{org_saved}","is_active":false,"error_code":"provider_error","error":"Access token expired; refresh failed: the native CLI removed this login and reported an authentication failure; a browser sign-in is needed","usage":null,"signin_due_soon":true,"signin_days_left":-2.25}}]}}'
  fi
  ;;
codex) printf '%s\n' '{{"accounts":[]}}' ;;
*) exit 2 ;;
esac
"#,
            repaired = repaired_flag.display(),
            org_active = ORG_ACTIVE,
            org_saved = ORG_SAVED,
        ),
    );

    program(
        &claude_login,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{calls}"
: > "{repaired}"
printf '%s\n' '{{"schema":"clarp.claude-login-repair/1","code":"repaired","detail_code":"identity_verified","cleanup_confirmed":true}}'
"#,
            calls = calls_log.display(),
            repaired = repaired_flag.display(),
        ),
    );

    let host = place.start_in(
        "",
        &[
            "--accounts",
            "select",
            "--seats-tool",
            hotseat.to_str().unwrap(),
            "--janitors-checked-every-ms",
            "100",
        ],
        &[
            ("CLARP_CLAUDE_LOGIN_PROGRAM", claude_login.to_str().unwrap()),
            ("CLARP_CODEX_PROGRAM", "/bin/false"),
        ],
    );

    let scanner = host.post("/agents", json!({"name": "Scanner", "backend": "codex"}))["session"]
        .as_str()
        .unwrap()
        .to_string();
    let job = host.post(
        "/janitors",
        json!({
            "session": scanner,
            "template_id": "account-hotseat",
            "options": { "auto_repair_auth": true }
        }),
    );
    let enabled = host.post(
        &format!("/janitors/{scanner}/enabled"),
        json!({"enabled": true, "expected_revision": job["janitor"]["revision"]}),
    );
    assert_eq!(enabled["janitor"]["enabled"], true);

    wait_for("claude-login repair to run for saved-expired", || {
        calls_log.exists()
    });
    wait_for(
        "post-repair hotseat list refresh to report saved-expired as ok",
        || {
            let status = host.get("/hotseat/status");
            status["providers"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|p| p["provider"] == "claude")
                .and_then(|p| p["accounts"].as_array())
                .into_iter()
                .flatten()
                .any(|a| a["alias"] == "saved-expired" && a["state"] == "ok")
        },
    );

    // Wait a couple of ticks to confirm repair is not re-invoked for healthy or excluded seats.
    std::thread::sleep(Duration::from_millis(350));
    let calls: Vec<String> = std::fs::read_to_string(&calls_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        calls,
        vec![format!(
            "repair saved-expired --expected-email expired@example.invalid --expected-org {ORG_SAVED} --json"
        )]
    );
}

#[test]
fn auto_repair_auth_disabled_never_invokes_claude_login() {
    let place = Place::new("hotseat-auto-repair-off");
    setup_default_profiles_dir(&place);

    let calls_log = place.root.join("claude-login-calls.log");
    let hotseat = place.root.join("hotseat");
    let claude_login = place.root.join("claude-login");

    program(
        &hotseat,
        &format!(
            r#"#!/bin/sh
case "$1" in
list)
  printf '%s\n' '{{"accounts":[{{"alias":"active-seat","email":"active@example.invalid","org_uuid":"{org_active}","is_active":true,"usage":{{"status":"allowed","available":true,"limited":false,"used_5h":0.1,"used_7d":0.1}}}},{{"alias":"saved-expired","email":"expired@example.invalid","org_uuid":"{org_saved}","is_active":false,"error_code":"auth_error","error":"Access token expired","usage":null,"signin_due_soon":true,"signin_days_left":-2.25}}]}}'
  ;;
codex) printf '%s\n' '{{"accounts":[]}}' ;;
*) exit 2 ;;
esac
"#,
            org_active = ORG_ACTIVE,
            org_saved = ORG_SAVED,
        ),
    );

    program(
        &claude_login,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{calls}"
printf '%s\n' '{{"schema":"clarp.claude-login-repair/1","code":"repaired","detail_code":"identity_verified","cleanup_confirmed":true}}'
"#,
            calls = calls_log.display(),
        ),
    );

    let host = place.start_in(
        "",
        &[
            "--accounts",
            "select",
            "--seats-tool",
            hotseat.to_str().unwrap(),
            "--janitors-checked-every-ms",
            "100",
        ],
        &[
            ("CLARP_CLAUDE_LOGIN_PROGRAM", claude_login.to_str().unwrap()),
            ("CLARP_CODEX_PROGRAM", "/bin/false"),
        ],
    );

    let scanner = host.post("/agents", json!({"name": "Scanner", "backend": "codex"}))["session"]
        .as_str()
        .unwrap()
        .to_string();
    let job = host.post(
        "/janitors",
        json!({
            "session": scanner,
            "template_id": "account-hotseat",
            "options": { "auto_repair_auth": false }
        }),
    );
    let enabled = host.post(
        &format!("/janitors/{scanner}/enabled"),
        json!({"enabled": true, "expected_revision": job["janitor"]["revision"]}),
    );
    assert_eq!(enabled["janitor"]["enabled"], true);

    wait_for("hotseat switcher to complete a Claude read", || {
        let status = host.get("/hotseat/status");
        status["providers"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|p| p["provider"] == "claude" && p["read_state"] == "ok")
    });
    std::thread::sleep(Duration::from_millis(350));
    assert!(
        !calls_log.exists(),
        "claude-login must never run when auto_repair_auth is false"
    );
}

#[test]
fn auto_repair_auth_persists_needs_user_and_backoff_across_restarts() {
    let place = Place::new("hotseat-auto-repair-durable");
    setup_default_profiles_dir(&place);

    let calls_log = place.root.join("claude-login-calls.log");
    let hotseat = place.root.join("hotseat");
    let claude_login = place.root.join("claude-login");

    program(
        &hotseat,
        &format!(
            r#"#!/bin/sh
case "$1" in
list)
  printf '%s\n' '{{"accounts":[{{"alias":"active-seat","email":"active@example.invalid","org_uuid":"{org_active}","is_active":true,"usage":{{"status":"allowed","available":true,"limited":false,"used_5h":0.1,"used_7d":0.1}}}},{{"alias":"due-soon","email":"due@example.invalid","org_uuid":"{org_due}","is_active":false,"error":null,"error_code":null,"signin_due_soon":true,"signin_days_left":3.5,"usage":{{"status":"allowed","available":true,"limited":false,"used_5h":0.1,"used_7d":0.1}}}}]}}'
  ;;
codex) printf '%s\n' '{{"accounts":[]}}' ;;
*) exit 2 ;;
esac
"#,
            org_active = ORG_ACTIVE,
            org_due = ORG_DUE,
        ),
    );

    program(
        &claude_login,
        &format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{calls}"
printf '%s\n' '{{"schema":"clarp.claude-login-repair/1","code":"needs_user","detail_code":"verification_required","cleanup_confirmed":true}}'
"#,
            calls = calls_log.display(),
        ),
    );

    let start_host = || {
        place.start_in(
            "",
            &[
                "--accounts",
                "select",
                "--seats-tool",
                hotseat.to_str().unwrap(),
                "--janitors-checked-every-ms",
                "100",
            ],
            &[
                ("CLARP_CLAUDE_LOGIN_PROGRAM", claude_login.to_str().unwrap()),
                ("CLARP_CODEX_PROGRAM", "/bin/false"),
            ],
        )
    };

    let host = start_host();
    let scanner = host.post("/agents", json!({"name": "Scanner", "backend": "codex"}))["session"]
        .as_str()
        .unwrap()
        .to_string();
    let job = host.post(
        "/janitors",
        json!({
            "session": scanner,
            "template_id": "account-hotseat",
            "options": { "auto_repair_auth": true }
        }),
    );
    let enabled = host.post(
        &format!("/janitors/{scanner}/enabled"),
        json!({"enabled": true, "expected_revision": job["janitor"]["revision"]}),
    );
    assert_eq!(enabled["janitor"]["enabled"], true);

    wait_for("first proactive due-soon repair attempt", || {
        calls_log.exists()
    });
    // Wait for durable settlement of needs_user in fleet.db before restarting.
    wait_for("durable needs_user settlement in kept seats record", || {
        kept_records(&place, "seats")
            .get("desk")
            .and_then(|desk| desk["repair"]["profiles"].as_object())
            .is_some_and(|profiles| {
                profiles
                    .values()
                    .any(|row| row["status"] == "needs_user" && row["last_code"] == "needs_user")
            })
    });
    // Confirm private email/org never landed in fleet.db.
    let kept_text = kept_records(&place, "seats")["desk"].to_string();
    assert!(!kept_text.contains("due@example.invalid"), "{kept_text}");
    assert!(!kept_text.contains(ORG_DUE), "{kept_text}");

    // Restart Host and verify needs_user + backoff prevent re-invoking claude-login.
    host.kill();
    let restarted = start_host();
    wait_for("restarted host to serve hotseat status", || {
        restarted.get("/hotseat/status")["schema"] == "clarp.hotseat-status/1"
    });
    std::thread::sleep(Duration::from_millis(350));

    let calls: Vec<String> = std::fs::read_to_string(&calls_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        calls,
        vec![format!(
            "repair due-soon --expected-email due@example.invalid --expected-org {ORG_DUE} --json"
        )]
    );
}
