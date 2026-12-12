#![allow(clippy::unwrap_used, clippy::expect_used)]

use serde_json::json;

use crate::*;

#[test]
fn opt_in_defaults_and_explicit_preferences() {
    let core = json!({"id": "clarp-sessions", "pack": "core"});
    let opt_off = json!({"id": "clarp-stories", "pack": "optional", "default_enabled": false});
    let opt_zero = json!({"id": "clarp-opt-zero", "pack": "optional", "default_enabled": 0});
    let opt_on = json!({"id": "clarp-plain", "pack": "optional"});

    assert!(default_enabled(&core));
    assert!(!default_enabled(&opt_off));
    assert!(!default_enabled(&opt_zero));
    assert!(default_enabled(&opt_on));

    let items = vec![
        core.clone(),
        opt_off.clone(),
        opt_zero.clone(),
        opt_on.clone(),
    ];
    assert_eq!(
        enrolled_with(&[], &[], &items, &mut |_| true).unwrap(),
        ["clarp-plain", "clarp-sessions"]
    );

    let on = vec!["clarp-stories".to_owned()];
    assert!(enabled_with(&opt_off, "clarp-stories", &on, &[]));
    assert_eq!(
        enrolled_with(&on, &[], &items, &mut |_| true).unwrap(),
        ["clarp-plain", "clarp-sessions", "clarp-stories"]
    );

    let off = vec!["clarp-plain".to_owned(), "clarp-sessions".to_owned()];
    assert!(!enabled_with(&opt_on, "clarp-plain", &[], &off));
    assert!(enabled_with(&core, "clarp-sessions", &[], &off));
    assert_eq!(
        enrolled_with(&on, &off, &items, &mut |_| true).unwrap(),
        ["clarp-sessions", "clarp-stories"]
    );

    let seed = json!({"skills_on": ["clarp-stories", "clarp-goal", "clarp-stories"]});
    assert_eq!(first_on(Some(&seed)), ["clarp-goal", "clarp-stories"]);
    assert!(first_on(None).is_empty());
}

#[test]
fn binary_dependency_gating_and_requires_bin() {
    let gh = json!({
        "id": "clarp-github-actions",
        "pack": "artifacts",
        "requires": ["gh"],
    });
    let mw = json!({
        "id": "clarp-message-watch",
        "pack": "messaging",
        "requires_bin": ["wacli"],
    });
    let opt_in_email = json!({
        "id": "clarp-email",
        "pack": "messaging",
        "default_enabled": false,
        "requires": ["himalaya"],
    });

    let bad = br#"{"skills": [{"id": "x", "requires_bin": "wacli"}]}"#;
    let mut noted = None;
    assert_eq!(
        manifest_noting(Some(bad), |index, problem| {
            noted = Some((index, problem.to_owned()));
        }),
        Err(Malformed)
    );
    assert_eq!(noted, Some((0, "requires_bin is not a list".to_owned())));

    let items = vec![gh.clone(), mw.clone(), opt_in_email.clone()];
    assert_eq!(
        enrolled_with(&[], &[], &items, &mut |_| false).unwrap(),
        Vec::<String>::new()
    );
    assert!(gated_by_requirements(
        &gh,
        "clarp-github-actions",
        &[],
        &[],
        false
    ));
    assert!(gated_by_requirements(
        &mw,
        "clarp-message-watch",
        &[],
        &[],
        false
    ));
    assert!(!gated_by_requirements(
        &opt_in_email,
        "clarp-email",
        &[],
        &[],
        false
    ));

    assert_eq!(
        enrolled_with(&[], &[], &items, &mut |bin| bin == "gh").unwrap(),
        ["clarp-github-actions"]
    );

    let forced = vec!["clarp-message-watch".to_owned(), "clarp-email".to_owned()];
    assert!(!gated_by_requirements(
        &mw,
        "clarp-message-watch",
        &forced,
        &[],
        false
    ));
    assert_eq!(
        enrolled_with(&forced, &[], &items, &mut |_| false).unwrap(),
        ["clarp-email", "clarp-message-watch"]
    );

    let facts = Facts {
        links: vec![(Root::Claude, Link::Missing), (Root::Codex, Link::Missing)],
        enabled: false,
        source: true,
        requirements: (false, vec!["gh".to_owned()]),
    };
    let gated_row = row_with(&gh, &facts, true);
    assert_eq!(gated_row["enabled"], false);
    assert_eq!(gated_row["health"], "dependency-missing");
    assert_eq!(gated_row["skipped_reason"], SKIPPED_MISSING_BINARY);
    let plain_row = row_with(&opt_in_email, &facts, false);
    assert_eq!(plain_row["health"], "inactive");
    assert!(plain_row.get("skipped_reason").is_none());
}

#[test]
fn stale_clarp_release_symlink_detection_preserves_user_skills() {
    let releases = ["/home/u/.local/share/clarp-host/releases"];
    assert!(is_clarp_release_link(
        "clarp-old",
        At::Link("/other/share/clarp-host/releases/deadbeef/skills/clarp-old"),
        &releases,
    ));
    assert!(is_clarp_release_link(
        "clarp-renamed",
        At::Link("/home/u/.local/share/clarp-host/releases/r1/skills/clarp-other"),
        &releases,
    ));
    assert!(!is_clarp_release_link(
        "clarp-car-mode-investigation",
        At::Thing,
        &releases,
    ));
    assert!(!is_clarp_release_link(
        "clarp-custom",
        At::Link("/home/u/dotfiles/my-skills/clarp-custom"),
        &releases,
    ));
    assert!(is_clarp_release_link(
        "clarp-whatsapp",
        At::Link("/home/u/.local/share/clarp-host/releases/r1/skills/clarp-whatsapp"),
        &releases,
    ));
    assert!(!is_clarp_release_link("whatsapp", At::Thing, &releases));
    assert!(!is_clarp_release_link(
        "whatsapp",
        At::Link("/home/u/.agents/skills/whatsapp"),
        &releases,
    ));
    assert!(!is_clarp_release_link(
        "my-skill",
        At::Link("/other/share/clarp-host/releases/r1/skills/my-skill"),
        &releases,
    ));
    assert!(is_clarp_release_link(
        "pod-old",
        At::Link("/home/u/.local/share/clarp-host/releases/r1/skills/pod-old"),
        &releases,
    ));
    assert!(is_clarp_release_link(
        "clarp-goal",
        At::Link("/home/u/.local/share/clarp/releases/r0/skills/clarp-goal"),
        &releases,
    ));
    assert!(!is_clarp_release_link(
        "pod-custom",
        At::Link("/home/u/dotfiles/my-skills/pod-custom"),
        &releases,
    ));
    assert!(!is_clarp_release_link("pod-custom", At::Thing, &releases));

    assert_eq!(at_start_for(Link::Modified, false, true), Act::Unlink);
    assert_eq!(at_start_for(Link::Modified, true, true), Act::Link);
    assert_eq!(at_start_for(Link::Modified, false, false), Act::Leave);
    assert_eq!(at_start_for(Link::Modified, true, false), Act::Leave);
}

#[test]
fn settled_releases_preserves_unknown_or_merges_partial_scans() {
    assert_eq!(
        settled_releases(None, vec!["r2".into()], true),
        Some(vec!["r2".into()])
    );
    assert_eq!(settled_releases(None, vec!["r2".into()], false), None);
    assert_eq!(
        settled_releases(Some(&["r1".into()]), vec!["r2".into()], false),
        Some(vec!["r1".into(), "r2".into()])
    );
}

#[test]
fn migrate_renamed_ids_maps_legacy_clarp_preferences_to_pod() {
    let items = vec![
        json!({"id": "pod-goal", "pack": "optional", "default_enabled": false}),
        json!({"id": "pod-stories", "pack": "optional", "default_enabled": false}),
        json!({"id": "pod-sessions", "pack": "core"}),
    ];
    let migrated = migrate_renamed_ids(
        &[
            "clarp-goal".into(),
            "clarp-stories".into(),
            "pod-stories".into(),
            "clarp-unknown".into(),
            "custom".into(),
        ],
        &items,
    )
    .unwrap();
    assert_eq!(
        migrated,
        ["clarp-unknown", "custom", "pod-goal", "pod-stories"]
    );
    assert_eq!(resolve_skill_id(&items, "clarp-goal").unwrap(), "pod-goal");
    assert_eq!(resolve_skill_id(&items, "pod-goal").unwrap(), "pod-goal");
    assert_eq!(
        resolve_skill_id(&items, "clarp-missing").unwrap(),
        "clarp-missing"
    );
}

#[test]
fn repo_manifest_keeps_eight_core_skills_and_gates_connectors_on_the_cli() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../skills/manifest.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    let items = manifest(Some(&bytes)).unwrap();
    assert_eq!(items.len(), 41);

    for removed in [
        "clarp-countdown",
        "clarp-podcast-history",
        "clarp-goal-bookkeeping",
        "clarp-notifications",
        "clarp-tasks",
        "clarp-whatsapp",
        "pod-countdown",
        "pod-podcast-history",
        "pod-goal-bookkeeping",
        "pod-notifications",
        "pod-tasks",
        "pod-whatsapp",
    ] {
        assert!(
            entry(&items, removed).unwrap().is_none(),
            "{removed} should be removed from skills/manifest.json"
        );
    }
    let calendar = entry(&items, "pod-calendar")
        .unwrap()
        .expect("pod-calendar must remain in skills/manifest.json");
    assert!(!default_enabled(calendar));

    let mut core_ids: Vec<String> = items
        .iter()
        .filter(|item| item.get("pack") == Some(&json!("core")))
        .map(|item| skill_id(item).unwrap())
        .collect();
    core_ids.sort();
    let expected_core = [
        "pod-agent-communication",
        "pod-background-jobs",
        "pod-decisions",
        "pod-files",
        "pod-media",
        "pod-self-prompt",
        "pod-sessions",
        "pod-sub-agents",
    ];
    assert_eq!(core_ids, expected_core);

    let without_cli =
        enrolled_with(&[], &[], &items, &mut |name| name != "pod-connectors").unwrap();
    assert_eq!(without_cli, expected_core);
    let mut clean = enrolled_with(&[], &[], &items, &mut |_| true).unwrap();
    let index = clean.iter().position(|id| id == "pod-connectors").unwrap();
    clean.remove(index);
    assert_eq!(clean, expected_core);
    let off = vec!["pod-connectors".to_string()];
    assert_eq!(
        enrolled_with(&[], &off, &items, &mut |_| true).unwrap(),
        expected_core
    );

    let roots = [(Root::Claude, Link::Healthy), (Root::Codex, Link::Healthy)];
    for id in [
        "pod-voice-adapters",
        "pod-stories",
        "pod-dashboards",
        "pod-janitors",
        "pod-calls",
        "pod-oracle-contact",
        "pod-issue-reporting",
        "pod-switch-agent-host",
        "pod-transcription",
        "pod-transcription-model-installation",
        "pod-avatar-generation",
        "pod-goal",
    ] {
        let item = entry(&items, id).unwrap().expect(id);
        assert_ne!(item.get("pack"), Some(&json!("core")), "{id}");
        assert!(!default_enabled(item), "{id} should be opt-in");
        let acts = change(Some(item), id, false, true, &roots).unwrap();
        assert_eq!(
            acts,
            vec![(Root::Claude, Act::Unlink), (Root::Codex, Act::Unlink)]
        );
    }

    let sessions = entry(&items, "pod-sessions").unwrap();
    assert_eq!(
        change(sessions, "pod-sessions", false, true, &roots),
        Err(Refusal::CoreStays)
    );
}
