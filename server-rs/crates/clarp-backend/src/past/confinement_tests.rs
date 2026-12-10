use super::*;
use clarp_kernel::grok_muse::Tool;

#[test]
fn native_session_lookups_follow_the_reference_for_names_and_files() {
    use std::os::unix::fs::symlink;
    use std::path::Component;

    let vectors: Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/session-ids-434-vectors.json"
    ))
    .unwrap();
    let root = std::env::temp_dir().join(format!("clarp-r70-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let db = rusqlite::Connection::open(root.join("native.db")).unwrap();
    db.execute_batch("CREATE TABLE session(id TEXT); CREATE TABLE message(id TEXT, session_id TEXT, time_created INTEGER, data TEXT);").unwrap();
    let mut names = 0;
    for row in vectors["names"].as_array().unwrap() {
        let expected = row[1].as_bool().unwrap();
        let id = row[0].as_str();
        assert_eq!(id.is_some_and(one_name), expected, "{row}");
        names += 1;
        // Only construct fixture names that the OS can represent as a single entry.
        let Some(id) = id.filter(|id| {
            !id.contains(['/', '\0'])
                && matches!(
                    Path::new(id).components().next(),
                    Some(Component::Normal(_))
                )
        }) else {
            continue;
        };
        for (tool, file) in [
            (
                "claude",
                root.join("claude/-work").join(format!("{id}.jsonl")),
            ),
            (
                "codex",
                root.join("codex")
                    .join(format!("rollout-2026-11-19T12-00-00-{id}.jsonl")),
            ),
            (
                "agy",
                root.join("agy/brain")
                    .join(id)
                    .join(".system_generated/logs/transcript.jsonl"),
            ),
            (
                "grok",
                root.join("grok").join(id).join("chat_history.jsonl"),
            ),
            (
                "muse",
                root.join("muse/2026/11/19").join(id).join("session.jsonl"),
            ),
        ] {
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "{}").unwrap();
            let store = root.join(tool);
            let found = match tool {
                "claude" => claude_transcript(&store, "/work", id, false).is_some(),
                "codex" => codex_rollout(&store, id).is_some(),
                "agy" => agy_transcript(&store, id).is_some(),
                "grok" => native_transcript_in(Tool::Grok, &store, id).is_some(),
                "muse" => native_transcript_in(Tool::Muse, &store, id).is_some(),
                _ => unreachable!(),
            };
            let accepted = if tool == "muse" {
                row[2].as_bool().unwrap()
            } else {
                expected
            };
            assert_eq!(found, accepted, "{tool}: {row}");
            std::fs::remove_file(file).unwrap();
        }
        // OpenCode and DeepSeek both open this store by the session's key.
        db.execute("INSERT INTO session VALUES (?)", [id]).unwrap();
        assert_eq!(
            crate::history::opencode::read(&root.join("native.db"), id).is_some(),
            expected,
            "{row}"
        );
    }
    let store = root.join("store");
    let alias = root.join("alias");
    let sibling = root.join("store-sibling");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    symlink(&store, &alias).unwrap();
    std::fs::write(store.join("file"), "").unwrap();
    std::fs::write(sibling.join("file"), "").unwrap();
    for (link, target) in [
        ("in-link", "file"),
        ("out-link", "../store-sibling/file"),
        ("twice", "in-link"),
        ("loop", "loop"),
        ("missing-link", "absent"),
    ] {
        symlink(target, store.join(link)).unwrap();
    }
    let mut locations = 0;
    for row in vectors["locations"].as_array().unwrap() {
        let file = alias.join(row[0].as_str().unwrap());
        assert_eq!(
            confined("claude", &alias.canonicalize().unwrap(), &file).is_some(),
            row[1].as_bool().unwrap(),
            "{row}"
        );
        locations += 1;
    }
    let mut rollouts = 0;
    for row in vectors["rollouts"].as_array().unwrap() {
        let file = store.join(row[0].as_str().unwrap());
        std::fs::write(&file, "").unwrap();
        assert_eq!(
            codex_rollout(&alias, "a1").is_some(),
            row[1].as_bool().unwrap(),
            "{row}"
        );
        std::fs::remove_file(file).unwrap();
        rollouts += 1;
    }
    assert_eq!((names, locations, rollouts), (235, 8, 19));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_claude_catalogue_offers_only_usable_files_in_the_store() {
    use std::os::unix::fs::symlink;

    let root = std::env::temp_dir().join(format!("clarp-r70-catalogue-{}", std::process::id()));
    let store = root.join("projects");
    let project = store.join("-work");
    std::fs::create_dir_all(&project).unwrap();
    let outside = root.join("elsewhere.jsonl");
    std::fs::write(&outside, "{}").unwrap();
    for name in ["usable", "_invalid", "_indexed"] {
        std::fs::write(project.join(format!("{name}.jsonl")), "{}").unwrap();
    }
    for name in ["indexed-link", "unindexed-link"] {
        symlink(&outside, project.join(format!("{name}.jsonl"))).unwrap();
    }
    let entries = json!({"entries":[
        {"sessionId":"usable","fullPath":outside,"summary":"beside the index"},
        {"sessionId":"declared","fullPath":outside},
        {"sessionId":"indexed-link"},
        {"sessionId":"_indexed","fullPath":project.join("usable.jsonl")}
    ]});
    let index = project.join("sessions-index.json");
    std::fs::write(&index, entries.to_string()).unwrap();
    let offered = || claude_sessions(&store, "/work", false, 20);
    let rows = offered();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["id"], "usable");
    assert_eq!(rows[0]["title"], "beside the index");
    std::fs::remove_file(&index).unwrap();
    let external_index = root.join("index.json");
    std::fs::write(&external_index, entries.to_string()).unwrap();
    symlink(external_index, index).unwrap();
    assert_eq!(offered()[0]["title"], "");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn all_native_session_lookups_require_one_name_and_a_file_in_the_store() {
    let root = std::env::temp_dir().join(format!("clarp-native-lookup-{}", std::process::id()));
    let outside = root.join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(&outside, "fixture").unwrap();
    let id = "00000000-1234-4321-abcd-000000000001";
    for tool in ["claude", "codex", "agy", "grok", "muse"] {
        let store = root.join(tool);
        let file = match tool {
            "claude" => store
                .join(claude_project("/work"))
                .join(format!("{id}.jsonl")),
            "codex" => store.join(format!("rollout-2026-11-18T12-00-00-{id}.jsonl")),
            "agy" => store
                .join("brain")
                .join(id)
                .join(".system_generated/logs/transcript.jsonl"),
            "grok" => store.join(id).join("chat_history.jsonl"),
            "muse" => store.join("2026/11/18").join(id).join("session.jsonl"),
            _ => unreachable!(),
        };
        let lookup = |name: &str| match tool {
            "claude" => claude_transcript(&store, "/work", name, false).is_some(),
            "codex" => codex_rollout(&store, name).is_some(),
            "agy" => agy_transcript(&store, name).is_some(),
            "grok" => native_transcript_in(Tool::Grok, &store, name).is_some(),
            "muse" => native_transcript_in(Tool::Muse, &store, name).is_some(),
            _ => unreachable!(),
        };
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "fixture").unwrap();
        assert!(lookup(id), "{tool}");
        for invalid in ["two/components", ".."] {
            assert!(!lookup(invalid), "{tool} {invalid}");
        }
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        assert!(!lookup(id), "{tool} accepted an outside file");
        if tool == "claude" {
            assert!(claude_transcript(&store, "/different", id, true).is_none());
        }
        if tool == "agy" {
            let db = store.join("conversations").join(format!("{id}.db"));
            std::fs::create_dir_all(db.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&outside, db).unwrap();
            assert!(!agy_kept(&store, id));
        }
    }
    std::fs::remove_dir_all(root).unwrap();
}
