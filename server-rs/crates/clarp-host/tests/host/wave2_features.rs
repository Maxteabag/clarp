//! Dashboards, Teams and Stories as `PodHostFeature`s (with Oracle, Goals and Janitors beside
//! them): registered, each serves what it served before; disabled at boot, none is registered:
//! its paths answer 404, its command or tool is not there, `modules` and `FEATURES` leave it
//! out, and it opens and starts nothing (no `teams.db`, no dashboards folder).

use super::*;

/// The owner's token both Hosts are started with.
const TOKEN: &str = "wave2-owner-token";

/// Every route of the three features, with a body where the route reads one.
fn feature_routes() -> Vec<(&'static str, &'static str, Option<Value>)> {
    vec![
        ("GET", "/dashboards", None),
        ("GET", "/dashboards/ops", None),
        ("PUT", "/dashboards/ops", Some(json!({ "html": "<p>x</p>" }))),
        ("DELETE", "/dashboards/ops", None),
        ("POST", "/dashboards/ops/action", Some(json!({ "action": "go" }))),
        ("GET", "/dashboards/ops/assets/a.png", None),
        ("GET", "/teams", None),
        ("POST", "/teams", Some(json!({ "name": "Runtime" }))),
        ("POST", "/teams/team-x", Some(json!({ "name": "Other" }))),
        ("DELETE", "/teams/team-x", None),
        ("POST", "/teams/team-x/members", Some(json!({ "agent_id": "a1" }))),
        ("DELETE", "/teams/team-x/members/a1", None),
        ("GET", "/teams/team-x/messages", None),
        ("POST", "/teams/team-x/messages", Some(json!({ "text": "hi" }))),
        ("POST", "/team-nudging", Some(json!({ "team_id": "team-x", "enabled": true }))),
        ("GET", "/oracle/status", None),
        ("GET", "/janitors", None),
        ("GET", "/janitor-policy", None),
    ]
}

#[test]
fn registered_dashboards_teams_and_stories_serve_what_they_served() {
    let place = Place::new("wave2-features-on");
    // An owner's token: the Oracle's routes answer only an authenticated caller.
    let host = place.start_with(TOKEN, &[]);

    let info = host.get("/server-info");
    let modules = info["modules"].as_array().unwrap();
    for key in ["dashboards", "teams", "stories", "oracle", "goals", "janitors"] {
        assert!(modules.contains(&json!(key)), "{key}: {info}");
    }
    assert_eq!(info["contract"]["features"]["teams"], 1, "{info}");
    assert!(info["contract"]["features"]["oracle"].is_number(), "{info}");
    assert!(info["contract"]["features"]["janitor_scheduled_tasks"].is_number(), "{info}");

    // Dashboards: written as a folder, listed, read with its HTML, an asset, deleted.
    let (status, saved) = host.ask(
        "PUT",
        "/dashboards/ops",
        Some(&json!({ "html": "<title>Ops</title><p>hi</p>", "order": 3 })),
    );
    assert_eq!(status, 200, "{saved}");
    assert_eq!(saved["id"], "ops", "{saved}");
    assert_eq!(saved["kind"], "html", "{saved}");
    assert_eq!(saved["html"], "<title>Ops</title><p>hi</p>", "{saved}");
    let dir = place.root.join("data/dashboards/ops");
    assert!(dir.join("dashboard.json").is_file());
    std::fs::write(dir.join("a.css"), "body{}").unwrap();
    let listed = host.get("/dashboards");
    assert_eq!(listed["dashboards"][0]["id"], "ops", "{listed}");
    assert_eq!(listed["dashboards"][0]["order"], 3, "{listed}");
    let (status, _) = host.ask("GET", "/dashboards/ops/assets/a.css", None);
    assert_eq!(status, 200);
    let (status, refused) = host.ask("GET", "/dashboards/Bad..Id", None);
    assert_eq!(status, 400, "{refused}");
    let (status, acked) = host.ask(
        "POST",
        "/dashboards/ops/action",
        Some(&json!({ "action": "go" })),
    );
    assert_eq!(status, 200, "{acked}");
    assert_eq!(acked["ok"], true, "{acked}");
    let (status, removed) = host.ask("DELETE", "/dashboards/ops", None);
    assert_eq!(status, 200, "{removed}");
    assert_eq!(removed, json!({ "ok": true, "id": "ops" }));
    let (status, _) = host.ask("GET", "/dashboards/ops", None);
    assert_eq!(status, 404);

    // Teams: teams.db is open, a team is made, listed and deleted.
    assert!(place.root.join("data/teams.db").is_file());
    let (status, made) = host.ask("POST", "/teams", Some(&json!({ "name": "Runtime" })));
    assert_eq!(status, 200, "{made}");
    let team = made["team"]["team_id"].as_str().unwrap().to_string();
    let listed = host.get("/teams");
    assert_eq!(listed["teams"][0]["name"], "Runtime", "{listed}");
    let (status, _) = host.ask("DELETE", &format!("/teams/{team}"), None);
    assert_eq!(status, 200);
    assert_eq!(host.get("/teams"), json!({ "teams": [] }));
    // `leader-decision` is the Teams feature's: asked outside a leader's turn, it refuses.
    let (exit, stdout, stderr) = tool(
        &host,
        &place.root,
        None,
        &["clarp-admin", "leader-decision", "search", "--question", "q"],
    );
    assert_eq!(exit, 1, "{stdout}{stderr}");
    assert!(stderr.contains("a current team leader must ask"), "{stderr}");

    // Even the legacy alias shows the current tool in help text.
    let (exit, stdout, stderr) = tool(&host, &place.root, None, &["clarp-story", "--help"]);
    assert_eq!(exit, 0, "{stdout}{stderr}");
    assert!(stdout.contains("usage: pod-story"), "{stdout}");

    // Oracle and Janitors still serve their routes.
    let (status, _) = host.ask("GET", "/oracle/status", None);
    assert_eq!(status, 200);
    let janitors = host.get("/janitors")["janitors"].as_array().unwrap().len();
    assert_eq!(janitors, clarp_kernel::janitors::roles().len());
}

#[test]
fn disabled_dashboards_teams_and_stories_are_never_registered_and_open_nothing() {
    let place = Place::new("wave2-features-off");
    let host = place.start_in(
        TOKEN,
        &[],
        &[(
            "CLARP_MODULES_DISABLE",
            "dashboards,teams,stories,oracle,goals,janitors",
        )],
    );

    let info = host.get("/server-info");
    let off = ["dashboards", "teams", "stories", "oracle", "goals", "janitors"];
    let expected: Vec<&str> = clarp_host::modules::Module::ALL
        .iter()
        .map(|module| module.key())
        .filter(|key| !off.contains(key))
        .collect();
    assert_eq!(info["modules"], json!(expected), "{info}");
    let features = &info["contract"]["features"];
    for capability in [
        "teams",
        "oracle",
        "oracle_contact",
        "oracle_internal_primary",
        "janitor_scheduled_tasks",
        "janitor_adaptive_intervals",
    ] {
        assert!(features.get(capability).is_none(), "{capability}: {info}");
    }
    assert!(features["module_manifest"].is_number(), "{info}");

    for (method, path, body) in feature_routes() {
        let (status, answer) = host.ask(method, path, body.as_ref());
        assert_eq!(status, 404, "{method} {path}: {answer}");
    }

    let (exit, stdout, stderr) = tool(
        &host,
        &place.root,
        None,
        &["clarp-admin", "leader-decision", "search", "--question", "q"],
    );
    assert_ne!(exit, 0, "{stdout}{stderr}");
    assert!(!stderr.contains("team leader"), "{stderr}");
    let (exit, stdout, stderr) = tool(&host, &place.root, None, &["clarp-story", "--help"]);
    assert_eq!(exit, 69, "{stdout}{stderr}");
    assert!(stderr.contains("not available"), "{stderr}");

    // Nothing of theirs was opened or seeded, and core chats still work.
    assert!(!place.root.join("data/teams.db").exists());
    assert!(!place.root.join("data/dashboards").exists());
    let snapshot = host.get("/agents/snapshot");
    assert!(
        snapshot["agents"].as_array().unwrap().is_empty(),
        "no janitor may be installed: {snapshot}"
    );
    let ada = host.new_agent("Ada");
    host.send(&ada, "Hello lean host", "wave2-1");
    wait_for("Ada answers with the features off", || {
        host.turns(&ada).len() >= 2 && host.state(&ada) == "done"
    });
}
