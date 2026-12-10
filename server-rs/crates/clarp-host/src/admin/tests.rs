#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::time::Duration;

use serde_json::json;

use super::import::{Followed, Wanted, Way, files, wanted};
use super::tool::{
    RESTART_GRACE, asks_again, from_stdin, host_in, installed_host, is_write_tool,
    unanswered_write_hint, wait_ends,
};
use super::*;

#[test]
fn the_goal_tools_dash_is_what_was_piped_in_once_a_call() {
    let args = |list: &[&str]| {
        list.iter()
            .map(|arg| (*arg).to_string())
            .collect::<Vec<_>>()
    };
    let piped = || Ok("{\"progress\":\"p\"}\n".to_string());
    for tool in ["pod-goal", "clarp-goal"] {
        assert_eq!(
            from_stdin(tool, args(&["checkpoint", "p1", "3", "-"]), piped),
            Ok(args(&["checkpoint", "p1", "3", "{\"progress\":\"p\"}\n"]))
        );
    }
    for tool in ["pod-agent-tasks", "clarp-agent-tasks"] {
        assert_eq!(
            from_stdin(tool, args(&["subgoal", "p1", "add", "-"]), piped),
            Ok(args(&["subgoal", "p1", "add", "{\"progress\":\"p\"}\n"]))
        );
    }
    let unread = || -> std::io::Result<String> { panic!("nothing is read without a dash") };
    assert_eq!(
        from_stdin("clarp-goal", args(&["get", "p1"]), unread),
        Ok(args(&["get", "p1"]))
    );
    assert_eq!(
        from_stdin(
            "clarp-admin",
            args(&["agent", "fork", "--spec", "-"]),
            unread
        ),
        Ok(args(&["agent", "fork", "--spec", "-"])),
        "another tool keeps its dash"
    );
    let twice = from_stdin("clarp-goal", args(&["act", "p1", "-", "x", "-"]), unread);
    assert!(twice.is_err_and(|why| why.contains("only one")));
    let broken = || Err(std::io::ErrorKind::InvalidData.into());
    let failed = from_stdin("clarp-goal", args(&["checkpoint", "p1", "3", "-"]), broken);
    assert!(failed.is_err_and(|why| why.contains("standard input")));
}

#[test]
fn a_wait_for_a_card_is_asked_again_through_a_restart_and_nothing_else_is() {
    let args = |list: &[&str]| {
        list.iter()
            .map(|arg| (*arg).to_string())
            .collect::<Vec<_>>()
    };
    let wait = |list: &[&str]| wait_ends("pod-agent-artifacts", &args(list));
    let wait_legacy = |list: &[&str]| wait_ends("clarp-agent-artifacts", &args(list));
    let minutes = |count: u64| Some(Duration::from_secs(count * 60));
    assert_eq!(wait(&["wait", "card-1", "--timeout", "300"]), minutes(5));
    assert_eq!(wait_legacy(&["wait", "card-1", "--timeout", "300"]), minutes(5));
    assert_eq!(wait(&["wait", "card-1", "--timeout=60"]), minutes(1));
    assert_eq!(
        wait(&["wait", "card-1"]),
        minutes(10),
        "the Host's own default"
    );
    assert_eq!(
        wait(&["input", "s", "t", "q"]),
        None,
        "a card is never made twice"
    );
    assert_eq!(wait(&[]), None);
    let ring = args(&["call", "ring", "--wait", "--reason", "x"]);
    assert_eq!(
        wait_ends("clarp-admin", &ring),
        None,
        "a ring is never asked again"
    );
    let second = Duration::from_secs(1);
    assert!(asks_again(minutes(5), Duration::ZERO, Duration::ZERO));
    assert!(asks_again(minutes(5), 60 * second, RESTART_GRACE - second));
    assert!(
        !asks_again(minutes(5), 60 * second, RESTART_GRACE),
        "a Host away this long is down"
    );
    assert!(
        !asks_again(minutes(1), 60 * second, Duration::ZERO),
        "the wait's own time is up"
    );
    assert!(
        !asks_again(None, Duration::ZERO, Duration::ZERO),
        "not a wait"
    );
}

#[test]
fn a_tool_finds_its_host_in_the_file_the_installer_wrote_and_in_no_other() {
    let written = "# Written by install-host.\n[server]\nkind = \"clarp-host\"\n\
                   bind_addr = \"127.0.0.1\"\nport = 7690\nauth_token = \"s3cret\"\n";
    assert_eq!(
        host_in(written),
        Some(("127.0.0.1:7690".to_string(), "s3cret".to_string()))
    );
    // A Python Host's file has the same fields, and is not this Host's.
    let python = "[server]\nbind_addr = \"127.0.0.1\"\nport = 7682\nauth_token = \"other\"\n";
    assert_eq!(host_in(python), None);
    // What stands under another heading is not the Host's address.
    let elsewhere = "[server]\nkind = \"clarp-host\"\n[tts]\nbind_addr = \"x\"\nport = 1\n";
    assert_eq!(host_in(elsewhere), None);
    assert_eq!(host_in(""), None);
}

#[test]
fn a_tool_falls_through_python_configs_to_the_installed_rust_host() {
    let root = crate::once::a_place("tool-host-test").unwrap();
    let explicit = root.join("explicit.toml");
    let config_dir = root.join("config-dir");
    let default_dir = root.join(".config/clarp-host");
    std::fs::create_dir(&config_dir).unwrap();
    std::fs::create_dir_all(&default_dir).unwrap();

    let python = "[server]\nbind_addr = \"127.0.0.1\"\nport = 7682\nauth_token = \"python\"\n";
    let rust = |port| {
        format!(
            "[server]\nkind = \"clarp-host\"\nbind_addr = \"127.0.0.1\"\nport = {port}\nauth_token = \"rust\"\n"
        )
    };
    std::fs::write(&explicit, python).unwrap();
    std::fs::write(config_dir.join("config.toml"), python).unwrap();
    std::fs::write(default_dir.join("config.toml"), rust(7690)).unwrap();
    let find = || {
        installed_host(|name| {
            let path = match name {
                "CLAUDE_PWA_CONFIG" => &explicit,
                "CLARP_CONFIG_DIR" => &config_dir,
                "HOME" => &root,
                _ => return None,
            };
            Some(path.as_os_str().to_owned())
        })
    };
    let fallback = find();
    std::fs::write(config_dir.join("config.toml"), rust(7691)).unwrap();
    let directory = find();
    std::fs::write(&explicit, rust(7692)).unwrap();
    let named = find();
    std::fs::remove_dir_all(root).unwrap();

    let expected = |port| Some((format!("127.0.0.1:{port}"), "rust".to_string()));
    assert_eq!(fallback, expected(7690));
    assert_eq!(directory, expected(7691));
    assert_eq!(named, expected(7692));
}

fn words(text: &str) -> impl Iterator<Item = String> + use<> {
    text.split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>()
        .into_iter()
}

#[test]
fn a_conversation_names_the_files_it_shows_and_a_path_of_the_machine_names_none() {
    let rows = [
        json!({ "text": "see ![a chart](clarp-media://asset/asset_AbC_123) and /media/asset_dEf-456." }),
        json!({ "text": "it is under /media/user/disk and ~/config/media/notes, not published" }),
        json!({ "text": "again clarp-media://asset/asset_AbC_123, and /media/asset_" }),
        json!({ "kind": "tool" }),
    ];
    let named = |rows: &[Value]| -> Vec<String> {
        let wanted = wanted(&[], &[], &[], rows);
        assert!(wanted.iter().all(|want| want.named_only));
        wanted.into_iter().map(|want| want.id).collect()
    };
    assert_eq!(named(&rows), ["asset_AbC_123", "asset_dEf-456"]);
}

#[test]
fn a_move_wants_the_agents_own_files_as_its_own_and_what_it_names_besides() {
    // Its pictures, the newest first as a Host lists them.
    let gallery = [
        json!({ "asset_id": "asset_new", "source_name": "new.png", "caption": "New",
                "created_by": "agent", "mime_type": "image/png", "created_at": 30 }),
        json!({ "asset_id": "asset_old", "source_name": "old.png", "caption": "",
                "created_by": "Alice", "mime_type": "image/png", "created_at": 10 }),
    ];
    // A film made of its own file, with a still that is one of its pictures; a report
    // whose page shows another agent's picture; notes that name nothing.
    let library = [
        json!({ "artifact": { "type": "video", "created_at": 20, "payload": {
            "url": "/media/asset_film", "file_name": "film.mp4", "mime_type": "video/mp4",
            "thumbnail_url": "/media/asset_old" } }, "revisions": [] }),
        json!({ "artifact": { "type": "html_form", "payload": {
            "content": "<img src=\"/media/asset_theirs\">" } },
            "revisions": [{ "payload": { "content": "<img src='/media/asset_before'>" } }] }),
        json!({ "artifact": { "type": "document", "payload": { "url": "/media/not-a-file" } } }),
    ];
    let plans = [json!({ "plan": { "title": "see clarp-media://asset/asset_planned" } })];
    let rows = [json!({ "text": "![x](clarp-media://asset/asset_new) and /media/asset_said" })];
    let wanted = wanted(&gallery, &library, &plans, &rows);
    let own: Vec<(&str, &str, &str, Option<i64>)> = wanted
        .iter()
        .filter(|want| !want.named_only)
        .map(|want| {
            (
                want.id.as_str(),
                want.name.as_str(),
                want.mime.as_str(),
                want.created_at,
            )
        })
        .collect();
    assert_eq!(
        own,
        [
            ("asset_old", "old.png", "image/png", Some(10)),
            ("asset_new", "new.png", "image/png", Some(30)),
            ("asset_film", "film.mp4", "video/mp4", Some(20)),
        ]
    );
    assert_eq!(
        (wanted[0].created_by.as_str(), wanted[1].caption.as_str()),
        ("Alice", "New")
    );
    let named: Vec<&str> = wanted
        .iter()
        .filter(|want| want.named_only)
        .map(|want| want.id.as_str())
        .collect();
    assert_eq!(
        named,
        [
            "asset_theirs",
            "asset_before",
            "asset_planned",
            "asset_said"
        ]
    );
}

#[test]
fn a_move_says_what_came_what_was_not_there_and_what_did_not_arrive() {
    let way = |files_from| Way {
        from: "old:1",
        source_token: "",
        files_from,
        host: "new:2",
        token: "",
        session: "koko",
    };
    let (one, two) = (way(None), way(Some(("other:3", ""))));
    let all = Followed {
        arrived: 9,
        ..Followed::default()
    };
    assert_eq!(
        all.told(&one),
        (
            "the 9 files it published or shows".to_string(),
            String::new()
        )
    );
    assert_eq!(Followed::default().told(&one).0, "no files");
    let some = Followed {
        arrived: 1,
        absent: 155,
        failed: 2,
        why: "this Host answered 400: bad size".to_string(),
        ..Followed::default()
    };
    let (came, more) = some.told(&one);
    assert_eq!(came, "the one file it published or shows");
    assert_eq!(
        more,
        "155 files that it names are not on the Host at old:1 either: there was nothing to \
         bring. If another Host has them, `clarp-host import --files --from old:1 --session \
         koko --files-from ADDR:PORT` can bring them before the move finishes.\n\
         2 files did not arrive (the first: this Host answered 400: bad size): \
         `clarp-host import --files --from old:1 --session koko` tries them again.\n"
    );
    let single = Followed {
        absent: 1,
        failed: 1,
        why: "why".to_string(),
        ..Followed::default()
    };
    let (_, more) = single.told(&one);
    assert!(more.starts_with(
        "One file that it names is not on the Host at old:1 either: there was nothing to \
         bring. If another Host has it, `clarp-host import"
    ));
    assert!(more.contains("--files-from ADDR:PORT` can bring it before the move finishes.\n"));
    assert!(more.contains("One file did not arrive (why): `clarp-host import --files"));
    assert!(more.ends_with("tries it again.\n"));
    // With another Host to ask: what it had is said, and what neither has.
    let found = Followed {
        arrived: 160,
        elsewhere: 72,
        absent: 3,
        ..Followed::default()
    };
    assert_eq!(
        found.told(&two),
        (
            "the 160 files it published or shows (72 of them from the Host at other:3)"
                .to_string(),
            "3 files that it names are on neither Host (old:1, other:3): there was nothing \
             to bring.\n"
                .to_string()
        )
    );
    let lone = Followed {
        arrived: 1,
        elsewhere: 1,
        absent: 1,
        ..Followed::default()
    };
    assert_eq!(
        lone.told(&two),
        (
            "the one file it published or shows (from the Host at other:3)".to_string(),
            "One file that it names is on neither Host (old:1, other:3): there was nothing \
             to bring.\n"
                .to_string()
        )
    );
    let every = Followed {
        arrived: 4,
        elsewhere: 4,
        ..Followed::default()
    };
    assert!(
        every
            .told(&two)
            .0
            .ends_with("(all from the Host at other:3)")
    );
    let first = Followed {
        arrived: 4,
        elsewhere: 1,
        ..Followed::default()
    };
    assert!(
        first
            .told(&two)
            .0
            .ends_with("(one of them from the Host at other:3)")
    );
    // Asked and not needed: nothing is said of the other Host.
    assert_eq!(all.told(&two).0, "the 9 files it published or shows");
}

#[test]
fn a_move_skips_removed_files() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    let source = TcpListener::bind("127.0.0.1:0").unwrap();
    let from = source.local_addr().unwrap().to_string();
    let serve = std::thread::spawn(move || {
        for (id, status) in [
            ("removed", "410 Gone"),
            ("also-removed", "410 Gone"),
            ("missing", "404 Not Found"),
        ] {
            let (stream, _) = source.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut request = BufReader::new(stream);
            let mut line = String::new();
            request.read_line(&mut line).unwrap();
            assert_eq!(line, format!("GET /media/{id} HTTP/1.1\r\n"));
            loop {
                line.clear();
                if request.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            write!(
                request.get_mut(),
                "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        }
    });
    let way = Way {
        from: &from,
        source_token: "",
        files_from: None,
        host: "127.0.0.1:0",
        token: "",
        session: "chat",
    };
    let wanted = ["removed", "also-removed", "missing"].map(|id| Wanted {
        id: id.to_string(),
        ..Wanted::default()
    });
    let followed = files(&way, &wanted);
    serve.join().unwrap();

    assert_eq!(
        followed,
        Followed {
            removed: 2,
            absent: 1,
            ..Followed::default()
        }
    );
    let (came, more) = followed.told(&way);
    assert_eq!(came, "no files");
    assert!(more.contains(&format!("2 files were removed on the Host at {from}.\n")));
    assert!(more.contains("One file that it names is not on the Host"));
    assert!(!more.contains("did not arrive"));
}

#[test]
fn a_files_only_retry_finishes_a_held_move() {
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;

    let serve = |script: Vec<(&str, u16, Value)>| {
        let script: Vec<_> = script
            .into_iter()
            .map(|(request, status, body)| (request.to_string(), status, body))
            .collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let worker = std::thread::spawn(move || {
            for (expected, status, response) in script {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut request = BufReader::new(stream);
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                assert_eq!(line, format!("{expected} HTTP/1.1\r\n"));
                let mut length = 0;
                loop {
                    line.clear();
                    if request.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(count) = line.strip_prefix("Content-Length: ") {
                        length = count.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                request.read_exact(&mut body).unwrap();
                match expected.as_str() {
                    "POST /agent-moved" => assert_eq!(
                        serde_json::from_slice::<Value>(&body).unwrap(),
                        json!({"session": "chat", "moved_to": {"host": "new", "id": "destination"}}),
                    ),
                    "POST /turn-queue/resume" => assert_eq!(
                        serde_json::from_slice::<Value>(&body).unwrap(),
                        json!({"session": "chat"}),
                    ),
                    _ => assert!(body.is_empty()),
                }
                let response = response.to_string();
                write!(
                    request.get_mut(),
                    "HTTP/1.1 {status} Reply\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            }
        });
        (address, worker)
    };

    let at = |paused, moved: Value| {
        json!({"agents": [{
            "session": "chat", "agent_id": "a-chat", "busy": false,
            "queue_paused": paused, "moved": moved,
        }]})
    };
    let held = at(true, Value::Null);
    let moved = json!({"to": {"host": "new", "id": "destination"}, "at": 100});
    let marked = at(false, moved);
    let identity = json!({"name": "new", "server_id": "destination"});
    let before_files = || {
        vec![
            ("GET /agents/snapshot", 200, at(false, Value::Null)),
            (
                "GET /log?session=chat&limit=1000",
                200,
                json!({"turns": []}),
            ),
            ("GET /task-plans?session=chat", 200, json!({})),
            (
                "GET /artifacts?session=chat&order=created&limit=500&offset=0",
                200,
                json!({}),
            ),
            (
                "GET /media?session=chat&limit=500",
                200,
                json!({"assets": [{"asset_id": "gone"}]}),
            ),
        ]
    };
    let run = |from: &str, host: &str| {
        import(
            [
                "--files",
                "--from",
                from,
                "--host",
                host,
                "--session",
                "chat",
            ]
            .map(str::to_string)
            .into_iter(),
            "",
            "",
            "",
        )
    };

    let mut source = before_files();
    source.extend([
        ("GET /media/gone", 410, json!({})),
        ("GET /agents/snapshot", 200, at(false, Value::Null)),
        (
            "GET /server-info",
            200,
            json!({"server_id": "source", "capabilities": {"features": ["agent_moved"]}}),
        ),
        ("GET /agents/snapshot", 200, at(false, Value::Null)),
        (
            "POST /agent-moved",
            200,
            json!({"ok": true, "session": "chat", "moved": marked["agents"][0]["moved"]}),
        ),
        ("GET /agents/snapshot", 200, marked.clone()),
        // Repeating the command for the now-finished move only reads the two snapshots.
        ("GET /agents/snapshot", 200, marked),
    ]);
    let (from, old) = serve(source);
    let (host, new) = serve(vec![
        ("GET /agents/snapshot", 200, held.clone()),
        ("GET /agents/snapshot", 200, held.clone()),
        ("GET /pairing/identity", 200, identity.clone()),
        (
            "POST /turn-queue/resume",
            200,
            json!({"session": "chat", "paused": false}),
        ),
        ("GET /agents/snapshot", 200, at(false, Value::Null)),
        ("GET /pairing/identity", 200, identity),
    ]);
    let report = run(&from, &host).unwrap();
    assert!(
        report.contains(&format!("One file was removed on the Host at {from}.")),
        "{report}"
    );
    assert!(
        report.ends_with("Its turn-start doors there now refuse it. It is resumed here."),
        "{report}"
    );
    assert_eq!(run(&from, &host).unwrap(), "The move is already finished.");
    old.join().unwrap();
    new.join().unwrap();

    let mut source = before_files();
    source.push(("GET /media/gone", 503, json!({})));
    let (from, old) = serve(source);
    let (host, new) = serve(vec![("GET /agents/snapshot", 200, held)]);
    let report = run(&from, &host).unwrap();
    assert!(report.contains("One file did not arrive"), "{report}");
    assert!(report.contains("The move is incomplete"), "{report}");
    assert!(report.contains("The copy here stays held"), "{report}");
    old.join().unwrap();
    new.join().unwrap();
}

#[test]
fn a_pairing_needs_an_address_and_a_host_that_answers() {
    assert!(pair(words(""), "").unwrap_err().contains("--url"));
    assert!(
        pair(words("--ttl soon --url http://x"), "")
            .unwrap_err()
            .contains("seconds")
    );
    assert!(
        pair(words("--what"), "")
            .unwrap_err()
            .contains("unknown argument")
    );
    // Nothing listens on port 1.
    let nobody = pair(words("--url http://x --host 127.0.0.1:1"), "");
    assert!(nobody.unwrap_err().contains("no Host answers"));
}

#[test]
fn the_relays_state_is_asked_of_a_host_that_answers() {
    assert!(network(words(""), "").unwrap_err().contains("relay status"));
    assert!(
        network(words("relay"), "")
            .unwrap_err()
            .contains("relay status")
    );
    assert!(
        network(words("relay status --what"), "")
            .unwrap_err()
            .contains("unknown argument")
    );
    // Nothing listens on port 1.
    let nobody = network(words("relay status --host 127.0.0.1:1"), "");
    assert!(nobody.unwrap_err().contains("no Host answers"));
}

#[test]
fn a_move_needs_to_know_where_from_and_whom() {
    assert!(
        import(words("--session maximus"), "", "", "")
            .unwrap_err()
            .contains("--from")
    );
    assert!(
        import(words("--from 127.0.0.1:1"), "", "", "")
            .unwrap_err()
            .contains("--session")
    );
    let nobody = import(
        words("--from http://127.0.0.1:1/ --session maximus"),
        "",
        "",
        "",
    );
    assert!(
        nobody
            .unwrap_err()
            .contains("no Host answers at 127.0.0.1:1")
    );
}

#[test]
fn write_tool_classification_and_unanswered_readback_hint() {
    let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_string()).collect::<Vec<_>>();
    for admin in ["pod-admin", "clarp-admin"] {
        assert!(is_write_tool(
            admin,
            &s(&["prompt", "--to", "ada", "--text", "hi"])
        ));
        assert!(is_write_tool(
            admin,
            &s(&["tell-user", "--from", "oak", "--text", "done"])
        ));
        assert!(is_write_tool(admin, &s(&["backup", "create", "/tmp/b"])));
        assert!(!is_write_tool(admin, &s(&["sessions"])));
        assert!(!is_write_tool(admin, &s(&["search", "foo"])));
        assert!(!is_write_tool(admin, &s(&["doctor"])));
        assert!(!is_write_tool(admin, &s(&["backup", "verify", "/tmp/b"])));
        assert!(!is_write_tool(admin, &s(&["prompt", "--help"])));
    }
    for bg in ["pod-agent-bg", "clarp-agent-bg"] {
        assert!(is_write_tool(bg, &s(&["ada", "job-finish", "j1"])));
        assert!(!is_write_tool(bg, &s(&["ada", "job-active", "j1"])));
    }
    for goal in ["pod-goal", "clarp-goal", "pod-agent-tasks", "clarp-agent-tasks"] {
        assert!(is_write_tool(goal, &s(&["checkpoint", "p1", "progress"])));
        assert!(!is_write_tool(goal, &s(&["get", "p1"])));
    }
    for story in ["pod-story", "clarp-story"] {
        assert!(is_write_tool(story, &s(&["publish", "shot.png"])));
        assert!(!is_write_tool(story, &s(&["list"])));
    }

    for admin in ["pod-admin", "clarp-admin"] {
        let prompt_hint = unanswered_write_hint(
            admin,
            &s(&["prompt", "--to", "ada", "--text", "deploy finished\nnow"]),
        );
        assert!(prompt_hint.contains("may yet land"), "{prompt_hint}");
        assert!(
            prompt_hint.contains("pod-admin search \"deploy finished now\" --session ada"),
            "{prompt_hint}"
        );

        let tell_hint = unanswered_write_hint(
            admin,
            &s(&["tell-user", "--from", "oak", "--text", "Blue."]),
        );
        assert!(
            tell_hint.contains("pod-admin search \"Blue.\" --session oak"),
            "{tell_hint}"
        );

        let generic_hint = unanswered_write_hint(admin, &s(&["agent", "create"]));
        assert!(generic_hint.contains("may yet land"), "{generic_hint}");
        assert!(
            generic_hint.contains("pod-admin search"),
            "{generic_hint}"
        );
    }
}
