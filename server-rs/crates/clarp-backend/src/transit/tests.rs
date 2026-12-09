use serde_json::json;
use sha2::{Digest as _, Sha256};

use super::*;

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "clarp-transit-{name}-{}-{}",
        std::process::id(),
        uuid4().unwrap()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn said() -> Vec<Said> {
    vec![
        Said::new(Role::User, "Fix the parser, please.", 1_800_000_000_000),
        Said::new(
            Role::Assistant,
            "Done: the parser reads both shapes now.",
            1_800_000_001_000,
        ),
        Said::new(Role::User, "   ", 1_800_000_002_000),
        Said::new(Role::User, "And the tests?", 1_800_000_003_000),
    ]
}

fn place(home: &Path) -> Place {
    Place {
        tool_home: home.to_path_buf(),
        cwd: "/home/someone/work/repo.x".into(),
        now_ms: 1_800_000_010_000,
        tool_version: Some("2.1.321".into()),
        model: Some("claude-opus-5-5".into()),
        program: None,
    }
}

fn read_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn used(id: &str, output: Option<&str>) -> Used {
    Used {
        id: id.into(),
        name: "Bash".into(),
        input: json!({"command": "cat notes.txt"}),
        output: output.map(str::to_string),
        failed: false,
        shortened: false,
        session: None,
    }
}

/// A conversation in which the agent used tools: one in its answer, one by itself after
/// it, and one whose turn was cut off.
fn said_with_tools() -> Vec<Said> {
    let mut said = said();
    said[1].tools = vec![used("toolu_01", Some("line one\nline two"))];
    let mut cut_off = Said::new(Role::Assistant, "", 1_800_000_004_000);
    cut_off.tools = vec![used("c-codex-item 7", None)];
    said.push(cut_off);
    said
}

#[test]
fn a_long_result_is_cut_with_how_much_was() {
    assert_eq!(cut("short", RESULT_MOST), "short");
    let long = "é".repeat(RESULT_MOST); // two bytes each
    let carried = cut(&long, RESULT_MOST);
    let (kept, marker) = carried.split_once('\n').unwrap();
    assert_eq!(kept.len(), RESULT_MOST);
    assert_eq!(
        marker,
        format!(
            "[\u{2026} {} more bytes of this were cut when the conversation moved.]",
            RESULT_MOST
        )
    );
    // A sign is never cut in half.
    let odd = format!("a{}", "é".repeat(RESULT_MOST));
    assert_eq!(
        cut(&odd, RESULT_MOST).split_once('\n').unwrap().0.len(),
        RESULT_MOST - 1
    );
    let mut shortened = used("x", Some(&format!("{}\u{2026}", "a".repeat(10))));
    shortened.shortened = true;
    assert!(shortened.result().ends_with("the rest was not carried.]"));
    assert!(!shortened.result().contains('\u{2026}'));
    assert!(used("x", None).result().contains("never returned"));
}

#[test]
fn what_tools_take_is_carried_in_the_budget() {
    let said = said_with_tools();
    let tools = said[1].size() - said[1].text.chars().count();
    assert!(tools > 0);
    assert_eq!(
        said[4].size(),
        said[4].tools[0].name.len()
            + said[4].tools[0].input_text().len()
            + said[4].tools[0].result().len()
    );
}

#[test]
fn claude_gets_the_calls_as_its_own_blocks() {
    let rows = ClaudeWriter::rows(&said_with_tools(), &place(Path::new("/x")), "s").unwrap();
    let turns = &rows[2..];
    // user, answer with its call, the result, user, user, a call by itself, its result.
    let kinds: Vec<&str> = turns
        .iter()
        .map(|row| row["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        ["user", "assistant", "user", "user", "assistant", "user"]
    );
    let answer = &turns[1]["message"];
    assert_eq!(answer["stop_reason"], "tool_use");
    assert_eq!(answer["content"][0]["type"], "text");
    let call = &answer["content"][1];
    assert_eq!(call["type"], "tool_use");
    assert_eq!(call["id"], "toolu_01");
    assert_eq!(call["name"], "Bash");
    assert_eq!(call["input"]["command"], "cat notes.txt");
    let result = &turns[2]["message"]["content"][0];
    assert_eq!(result["type"], "tool_result");
    assert_eq!(result["tool_use_id"], "toolu_01");
    assert_eq!(result["content"], "line one\nline two");
    assert_eq!(result["is_error"], false);
    assert_eq!(turns[2]["parentUuid"], turns[1]["uuid"]);
    // An answer of no words is its call alone; a call that never returned is an error.
    let alone = &turns[4]["message"]["content"];
    assert_eq!(alone.as_array().unwrap().len(), 1);
    assert_eq!(alone[0]["id"], "c-codex-item_7", "an id Claude takes");
    assert_eq!(
        turns[5]["message"]["content"][0]["tool_use_id"],
        "c-codex-item_7"
    );
    assert_eq!(turns[5]["message"]["content"][0]["is_error"], true);
}

#[test]
fn codex_gets_the_calls_as_function_calls_with_their_output() {
    let rows = CodexWriter::rows(&said_with_tools(), &place(Path::new("/x")), "t");
    let items: Vec<&Value> = rows[1..].iter().map(|row| &row["payload"]).collect();
    let kinds: Vec<&str> = items
        .iter()
        .map(|item| item["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "message",
            "message",
            "function_call",
            "function_call_output",
            "message",
            "function_call",
            "function_call_output"
        ]
    );
    assert_eq!(items[2]["name"], "Bash");
    assert_eq!(items[2]["call_id"], "toolu_01");
    let arguments: Value =
        serde_json::from_str(items[2]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(arguments["command"], "cat notes.txt");
    assert_eq!(items[3]["call_id"], "toolu_01");
    assert_eq!(items[3]["output"], "line one\nline two");
}

#[test]
fn a_call_id_too_long_for_the_target_is_made_short_and_stays_paired() {
    let long = format!(
        "c-clarp-admin-{}-exec-{}",
        "0123456789abcdef", "6f1c2d3e-4a5b-4c6d-8e7f-90a1b2c3d4e5"
    );
    assert!(long.len() > 70);
    let carried = used(&long, Some("done")).call_id(1);
    assert!(carried.len() <= CALL_ID_MOST, "{carried}");
    assert!(carried.starts_with("call_"));
    // The same on every call, and not the same for another long id.
    assert_eq!(carried, used(&long, None).call_id(9));
    assert_eq!(
        carried,
        "call_".to_string() + &format!("{:x}", Sha256::digest(long.as_bytes()))[..32]
    );
    assert_ne!(carried, used(&format!("{long}x"), None).call_id(1));
    // An id that fits stays as it is.
    let fits = "a".repeat(CALL_ID_MOST);
    assert_eq!(used(&fits, None).call_id(1), fits);

    let mut said = said();
    said[1].tools = vec![used(&long, Some("line one"))];
    let rows = CodexWriter::rows(&said, &place(Path::new("/x")), "t");
    let ids: Vec<&Value> = rows
        .iter()
        .filter(|row| row["payload"]["call_id"].is_string())
        .map(|row| &row["payload"]["call_id"])
        .collect();
    assert_eq!(ids.len(), 2, "a call and its output");
    assert_eq!(ids[0], ids[1]);
    assert_eq!(ids[0], carried.as_str());

    let rows = ClaudeWriter::rows(&said, &place(Path::new("/x")), "s").unwrap();
    let call = rows.iter().find_map(|row| {
        row["message"]["content"]
            .as_array()?
            .iter()
            .find(|b| b["type"] == "tool_use")
            .cloned()
    });
    let result = rows.iter().find_map(|row| {
        row["message"]["content"]
            .as_array()?
            .iter()
            .find(|b| b["type"] == "tool_result")
            .cloned()
    });
    assert_eq!(call.unwrap()["id"], carried.as_str());
    assert_eq!(result.unwrap()["tool_use_id"], carried.as_str());

    let export = OpenCodeWriter::export(&said, &place(Path::new("/x")), "ses_x").unwrap();
    assert_eq!(
        export["messages"][1]["parts"][1]["callID"],
        carried.as_str()
    );
}

#[test]
fn claude_writer_fills_empty_failed_tool_results_and_validates_prepared_sessions() {
    // Issue #938: a Codex history with a failed tool call whose output is empty or
    // whitespace-only must carry a non-empty error description while preserving call ID and
    // is_error, and must pass destination validation.
    let mut said = said();
    let mut empty_err = used("call_codex_err_1", Some(""));
    empty_err.failed = true;
    let mut blank_err = used("call_codex_err_2", Some("   \n\t "));
    blank_err.failed = true;
    said[1].tools = vec![empty_err, blank_err];

    let home = std::env::temp_dir().join(format!(
        "clarp-transit-938-{}-{}",
        std::process::id(),
        uuid4().unwrap()
    ));
    let written = ClaudeWriter.write(&said, &place(&home)).unwrap();
    assert!(ClaudeWriter.validate(&written).is_ok());

    let rows = ClaudeWriter::rows(&said, &place(&home), "s").unwrap();
    let results: Vec<&Value> = rows
        .iter()
        .filter_map(|row| row["message"]["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .collect();
    assert_eq!(results.len(), 2);
    for (block, expected_id) in results.iter().zip(["call_codex_err_1", "call_codex_err_2"]) {
        assert_eq!(block["tool_use_id"], expected_id);
        assert_eq!(block["is_error"], true);
        assert!(
            !block["content"].as_str().unwrap().trim().is_empty(),
            "empty failed tool_result must receive a non-empty error description: {block}"
        );
    }

    // Validation rejects a prepared Claude session containing an empty failed tool_result.
    let bad = home.join("bad.jsonl");
    let bad_rows = [
        json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "content": [{"type": "tool_use", "id": "call_bad", "name": "Bash", "input": {}}]
            }
        }),
        json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "call_bad", "content": "", "is_error": true}]
            }
        }),
    ];
    std::fs::write(&bad, lines(&bad_rows)).unwrap();
    let err = ClaudeWriter::validate_file(&bad).unwrap_err();
    assert!(
        err.why().contains("empty content"),
        "unexpected validation error: {err}"
    );

    written.undo();
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn grok_gets_the_calls_as_quoted_blocks() {
    let (rows, _) = GrokWriter::rows(&said_with_tools());
    let answer = rows[1]["content"].as_str().unwrap();
    assert_eq!(
        answer,
        "Done: the parser reads both shapes now.\n\n[Tool call: Bash]\n\
         Input: {\"command\":\"cat notes.txt\"}\nResult:\n> line one\n> line two\n\
         [End of tool call]"
    );
    let alone = rows.last().unwrap()["content"].as_str().unwrap();
    assert!(alone.starts_with("[Tool call: Bash]"), "{alone}");
}

#[test]
fn opencode_gets_the_calls_as_tool_parts() {
    let export =
        OpenCodeWriter::export(&said_with_tools(), &place(Path::new("/x")), "ses_x").unwrap();
    let answer = &export["messages"][1]["parts"];
    assert_eq!(answer[0]["type"], "text");
    let tool = &answer[1];
    assert_eq!(tool["type"], "tool");
    assert_eq!(tool["callID"], "toolu_01");
    assert_eq!(tool["tool"], "Bash");
    assert_eq!(tool["state"]["status"], "completed");
    assert_eq!(tool["state"]["output"], "line one\nline two");
    assert_eq!(tool["state"]["input"]["command"], "cat notes.txt");
    // Its parts sort after its text and before the next message.
    let ids: Vec<&str> = export["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| {
            std::iter::once(message["info"]["id"].as_str().unwrap()).chain(
                message["parts"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| p["id"].as_str().unwrap()),
            )
        })
        .map(|id| &id[4..16])
        .collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted);
    let cut_off = &export["messages"].as_array().unwrap().last().unwrap()["parts"][0];
    assert_eq!(cut_off["state"]["status"], "error");
}

#[test]
fn claude_transcripts_give_the_whole_of_what_the_host_shortened() {
    let projects = temp("whole");
    let session = uuid4().unwrap();
    let cwd = "/home/someone/work/repo.x";
    let dir = projects.join(crate::past::claude_project(cwd));
    std::fs::create_dir_all(&dir).unwrap();
    let whole = "w".repeat(RESULT_MOST + 100);
    let rows = [
        json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "toolu_long"}]}}),
        json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_long", "content": whole}]}}),
        json!({"type": "user", "message": {"content": [
            {"type": "tool_result", "tool_use_id": "toolu_pic", "content": [
                {"type": "image", "source": {"type": "base64", "data": "aGk="}}]}]}}),
    ];
    std::fs::write(dir.join(format!("{session}.jsonl")), lines(&rows)).unwrap();
    let mut long = used("toolu_long", Some(&format!("{}\u{2026}", "w".repeat(4000))));
    long.shortened = true;
    long.session = Some(session.clone());
    let mut picture = used("toolu_pic", Some(""));
    picture.input = json!({"file_path": "/work/shot.png"});
    picture.session = Some(session.clone());
    let mut elsewhere = used("toolu_gone", Some(&format!("{}\u{2026}", "g".repeat(4000))));
    elsewhere.shortened = true;
    elsewhere.session = Some(uuid4().unwrap());
    let mut said = vec![Said::new(Role::Assistant, "Looked.", 1)];
    said[0].tools = vec![long, picture, elsewhere];
    whole_results(&mut said, &projects, cwd);
    let [long, picture, elsewhere] = &said[0].tools[..] else {
        panic!("three calls");
    };
    assert!(!long.shortened);
    assert_eq!(long.output.as_deref(), Some(whole.as_str()));
    assert!(
        long.result()
            .ends_with("100 more bytes of this were cut when the conversation moved.]")
    );
    assert_eq!(
        picture.output.as_deref(),
        Some("[A picture, not carried: it is the file /work/shot.png.]")
    );
    assert!(
        elsewhere.shortened,
        "a session Claude does not have leaves the record's"
    );
    std::fs::remove_dir_all(projects).unwrap();
}

#[test]
fn a_target_is_given_about_sixty_percent_of_its_model() {
    assert_eq!(budget("claude", "opus"), 200_000 * 6 / 10 * 3);
    assert_eq!(budget("claude", "opus[1m]"), 1_000_000 * 6 / 10 * 3);
    assert_eq!(budget("codex", "gpt-5.5"), 272_000 * 6 / 10 * 3);
    assert!(budget("opencode", "anything") < budget("grok", "grok-4.6"));
}

fn long_said() -> Vec<Said> {
    (0..10)
        .map(|at| {
            let role = if at % 2 == 0 {
                Role::User
            } else {
                Role::Assistant
            };
            Said::new(role, format!("{at}:{}", "x".repeat(9_998)), at)
        })
        .collect()
}

#[test]
fn what_fits_goes_whole_and_nothing_stands_at_its_head() {
    let fitted = fitted(&long_said(), 1_000_000, None, "Claude Code", "Codex");
    assert_eq!(
        fitted,
        Fitted {
            from: 0,
            head: None,
            summarized: false
        }
    );
    assert_eq!(with_head(&long_said(), &fitted), long_said());
}

#[test]
fn what_does_not_fit_is_summarized_at_the_head_within_the_budget() {
    let said = long_said();
    let budget = 60_000;
    let summary = Summary {
        text: "The user wants the parser fixed.".into(),
        by: SummaryBy::Agent,
    };
    let fitted = fitted(&said, budget, Some(&summary), "Claude Code", "Codex");
    assert!(fitted.summarized);
    // Room is kept for the summary: what goes as it was is the newest that fit beside it.
    assert_eq!(fitted.from, kept_from(&said, budget - SUMMARY_MOST - 1_000));
    let head = fitted.head.clone().unwrap();
    assert!(head.starts_with(&format!(
        "[Clarp: this conversation moved from Claude Code to Codex. Its {} oldest turns",
        fitted.from
    )));
    assert!(head.contains("written by the agent itself, just before the move:]"));
    assert!(head.ends_with("The user wants the parser fixed."));
    let carried = with_head(&said, &fitted);
    assert_eq!(carried[0].role, Role::User);
    assert_eq!(carried[0].text, head);
    assert_eq!(&carried[1..], &said[fitted.from..]);
    assert!(carried.iter().map(Said::size).sum::<usize>() <= budget);

    // No summary: a note that the oldest were left out.
    let left = super::fitted(&said, budget, None, "Claude Code", "Codex");
    assert!(!left.summarized);
    assert_eq!(left.from, fitted.from);
    assert!(
        left.head
            .unwrap()
            .contains("were left out: no summary of them could be written")
    );
    let by_model = Summary {
        text: "x".repeat(SUMMARY_MOST * 2),
        by: SummaryBy::Model("Claude Code (haiku)".into()),
    };
    let cut = super::fitted(&said, budget, Some(&by_model), "Claude Code", "Codex");
    let head = cut.head.unwrap();
    assert!(head.contains("written by Claude Code (haiku), from Clarp's record:]"));
    assert!(
        head.chars().count() < SUMMARY_MOST + 1_000,
        "a long summary is cut"
    );
}

#[test]
fn another_model_reads_the_end_of_the_older_part() {
    let said = long_said();
    let (instructions, asked, schema) = summary_reading(&said, 25_000);
    assert_eq!(instructions, SUMMARY_ASK);
    assert!(asked.contains("Assistant: 9:x") && asked.contains("User: 8:x"));
    assert!(!asked.contains("7:x"), "only what fits, newest kept");
    let schema: Value = serde_json::from_str(&schema).unwrap();
    assert_eq!(schema["required"][0], "summary");
    let turn = summary_turn("Codex", "Fix   the\nparser, please.");
    assert!(turn.contains("move to Codex"));
    assert!(turn.contains("\u{201c}Fix the parser, please.\u{201d}"));
    assert!(turn.contains("Do not use any tool"));
}

/// Writes, with the writers themselves, a Claude session and a Codex rollout in which a
/// tool returned a code word that no text holds, followed by another prompt of the user's:
/// what a live resume is to read back (issue 720). Only when asked:
/// `CLARP_BUILD_ENV="CLARP_TRANSIT_PROOF_DIR=/dir CLARP_TRANSIT_PROOF_WORD=word
/// CLARP_TRANSIT_PROOF_CWD=/cwd" tools/build test -p clarp-backend proof -- --ignored`.
#[test]
#[ignore = "writes sessions for a live resume"]
fn proof_sessions_for_a_live_resume() {
    let dir = PathBuf::from(std::env::var("CLARP_TRANSIT_PROOF_DIR").unwrap());
    let word = std::env::var("CLARP_TRANSIT_PROOF_WORD").unwrap();
    let cwd = std::env::var("CLARP_TRANSIT_PROOF_CWD").unwrap();
    let mut said = vec![
        Said::new(
            Role::User,
            "Please look at the note file in this folder.",
            1_800_000_000_000,
        ),
        Said::new(Role::Assistant, "I'll read it.", 1_800_000_001_000),
        Said::new(
            Role::User,
            "Thanks. Keep what it says in mind.",
            1_800_000_003_000,
        ),
        Said::new(Role::Assistant, "Noted.", 1_800_000_004_000),
    ];
    said[1].tools = vec![Used {
        id: "toolu_01ProofRead".into(),
        name: "Read".into(),
        input: json!({"file_path": format!("{cwd}/note.txt")}),
        output: Some(format!("The code word is {word}.")),
        failed: false,
        shortened: false,
        session: None,
    }];
    for (backend, writer) in [
        ("claude", &ClaudeWriter as &dyn Writer),
        ("codex", &CodexWriter),
    ] {
        let mut place = place(&dir.join(backend));
        place.cwd = cwd.clone();
        place.model = None;
        place.tool_version = Some(
            if backend == "claude" {
                "2.1.321"
            } else {
                "0.167.1"
            }
            .into(),
        );
        let written = writer.write(&said, &place).unwrap();
        println!("{backend} session {}", written.session);
    }
}

#[test]
fn ids_have_their_versions() {
    let four = uuid4().unwrap();
    assert_eq!(four.len(), 36);
    assert_eq!(&four[14..15], "4");
    assert!(matches!(&four[19..20], "8" | "9" | "a" | "b"));
    let seven = uuid7(1_800_000_000_000).unwrap();
    assert_eq!(&seven[14..15], "7");
    // The time leads: 1_800_000_000_000 ms is 0x01a3185c5000.
    assert_eq!(&seven[..13], "01a3185c-5000");
    assert!(clarp_kernel::native_session_name(&four));
}

#[test]
fn the_newest_turns_are_kept_within_the_budget() {
    let said = said();
    assert_eq!(kept_from(&said, 10_000), 0);
    // "And the tests?" (14) + "   " (3) fit in 20; the answer before them does not.
    assert_eq!(kept_from(&said, 20), 2);
    assert_eq!(kept_from(&said, 0), 4);
}

/// The shape Claude Code resumes: what `transit`'s notes and a transcript of 2.1.321 hold.
#[test]
fn a_claude_session_is_written_as_claude_code_writes_one() {
    let home = temp("claude");
    let written = ClaudeWriter.write(&said(), &place(&home)).unwrap();
    assert!(clarp_kernel::native_session_name(&written.session));
    let file = home
        .join("projects")
        .join("-home-someone-work-repo-x")
        .join(format!("{}.jsonl", written.session));
    assert_eq!(written.files(), std::slice::from_ref(&file));
    let rows = read_lines(&file);
    assert_eq!(rows[0]["type"], "mode");
    assert_eq!(rows[1]["type"], "permission-mode");
    let turns: Vec<&Value> = rows[2..].iter().collect();
    // The empty one is not carried.
    assert_eq!(turns.len(), 3);
    assert_eq!(written.carried, 3);
    let mut parent = Value::Null;
    for row in &turns {
        for key in [
            "uuid",
            "parentUuid",
            "timestamp",
            "sessionId",
            "cwd",
            "version",
            "gitBranch",
            "userType",
            "entrypoint",
            "isSidechain",
        ] {
            assert!(row.get(key).is_some(), "{key} missing");
        }
        assert_eq!(row["sessionId"], written.session.as_str());
        assert_eq!(row["parentUuid"], parent);
        assert_eq!(row["cwd"], "/home/someone/work/repo.x");
        parent = row["uuid"].clone();
    }
    assert_eq!(turns[0]["type"], "user");
    assert_eq!(turns[0]["message"]["role"], "user");
    assert!(turns[0]["message"]["content"].is_string());
    assert_eq!(turns[0]["message"]["content"], "Fix the parser, please.");
    assert_eq!(turns[0]["timestamp"], "2027-01-15T08:00:00.000Z");
    let answer = &turns[1]["message"];
    assert_eq!(turns[1]["type"], "assistant");
    assert!(
        answer["content"].is_array(),
        "an answer's content is a list of blocks"
    );
    assert_eq!(answer["content"][0]["type"], "text");
    assert_eq!(
        answer["content"][0]["text"],
        "Done: the parser reads both shapes now."
    );
    for key in ["role", "type", "id", "model", "stop_reason", "usage"] {
        assert!(answer.get(key).is_some(), "{key} missing");
    }
    written.undo();
    assert!(!file.exists());
    std::fs::remove_dir_all(home).unwrap();
}

fn codex_index(home: &Path) -> PathBuf {
    let index = home.join("state_5.sqlite");
    let db = rusqlite::Connection::open(&index).unwrap();
    // The table as Codex 0.167 has it, its required columns and a few of the others.
    db.execute_batch(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL, created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL, source TEXT NOT NULL, model_provider TEXT NOT NULL,
            cwd TEXT NOT NULL, title TEXT NOT NULL, sandbox_policy TEXT NOT NULL,
            approval_mode TEXT NOT NULL, tokens_used INTEGER NOT NULL DEFAULT 0,
            has_user_event INTEGER NOT NULL DEFAULT 0, archived INTEGER NOT NULL DEFAULT 0,
            cli_version TEXT NOT NULL DEFAULT '', first_user_message TEXT NOT NULL DEFAULT '',
            model TEXT, preview TEXT NOT NULL DEFAULT '',
            history_mode TEXT NOT NULL DEFAULT 'legacy', originator TEXT);",
    )
    .unwrap();
    index
}

#[test]
fn a_codex_rollout_begins_with_its_meta_and_is_indexed() {
    let home = temp("codex");
    let index = codex_index(&home);
    let mut at = place(&home);
    at.tool_version = Some("0.167.1".into());
    at.model = Some("gpt-5.5".into());
    let written = CodexWriter.write(&said(), &at).unwrap();
    assert_eq!(&written.session[14..15], "7");
    let file = written.files()[0].clone();
    let name = file.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("rollout-2027-01-1"), "{name}");
    assert!(name.ends_with(&format!("-{}.jsonl", written.session)));
    // Where the Host's own reader finds a thread's rollout.
    assert_eq!(
        crate::past::codex_rollout(&home.join("sessions"), &written.session),
        Some(file.canonicalize().unwrap())
    );
    let rows = read_lines(&file);
    assert_eq!(rows[0]["type"], "session_meta");
    assert_eq!(rows[0]["payload"]["id"], written.session.as_str());
    assert_eq!(rows[0]["payload"]["cwd"], "/home/someone/work/repo.x");
    let roles: Vec<&str> = rows[1..]
        .iter()
        .map(|row| {
            assert_eq!(row["type"], "response_item");
            assert_eq!(row["payload"]["type"], "message");
            row["payload"]["role"].as_str().unwrap()
        })
        .collect();
    assert_eq!(roles, ["user", "assistant", "user"]);
    assert_eq!(rows[1]["payload"]["content"][0]["type"], "input_text");
    assert_eq!(rows[2]["payload"]["content"][0]["type"], "output_text");
    assert_eq!(
        rows[2]["payload"]["content"][0]["text"],
        "Done: the parser reads both shapes now."
    );
    let db = rusqlite::Connection::open(&index).unwrap();
    let (path, cwd, title, source, model): (String, String, String, String, String) = db
        .query_row(
            "SELECT rollout_path, cwd, title, source, model FROM threads WHERE id = ?1",
            [&written.session],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(path, file.display().to_string());
    assert_eq!(cwd, "/home/someone/work/repo.x");
    assert_eq!(title, "Fix the parser, please.");
    assert_eq!(source, "exec");
    assert_eq!(model, "gpt-5.5");
    let thread = written.session.clone();
    written.undo();
    assert!(!file.exists());
    let left: i64 = db
        .query_row(
            "SELECT count(*) FROM threads WHERE id = ?1",
            [&thread],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(left, 0);
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_codex_index_it_cannot_fill_leaves_nothing_behind() {
    let home = temp("codex-unknown");
    let db = rusqlite::Connection::open(home.join("state_9.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL,
         created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, source TEXT NOT NULL,
         model_provider TEXT NOT NULL, cwd TEXT NOT NULL, title TEXT NOT NULL,
         sandbox_policy TEXT NOT NULL, approval_mode TEXT NOT NULL,
         something_new TEXT NOT NULL);",
    )
    .unwrap();
    let failed = CodexWriter.write(&said(), &place(&home)).unwrap_err();
    assert_eq!(failed.stage(), "register");
    assert!(failed.why().contains("something_new"));
    let mut files = Vec::new();
    let mut dirs = vec![home.join("sessions")];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.path().is_dir() {
                dirs.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    assert!(files.is_empty(), "{files:?}");
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_codex_home_without_an_index_gets_the_rollout_alone() {
    let home = temp("codex-bare");
    let written = CodexWriter.write(&said(), &place(&home)).unwrap();
    assert!(written.files()[0].is_file());
    written.undo();
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn a_grok_session_has_its_history_and_a_summary_that_names_a_model() {
    let home = temp("grok");
    let mut at = place(&home);
    at.model = None;
    // An older session says which model Grok runs.
    let older = home.join("sessions").join("x").join("older");
    std::fs::create_dir_all(&older).unwrap();
    std::fs::write(
        older.join("summary.json"),
        r#"{"current_model_id": "grok-build-2", "last_active_at": "2026-11-01T00:00:00Z"}"#,
    )
    .unwrap();
    let written = GrokWriter.write(&said(), &at).unwrap();
    assert_eq!(&written.session[14..15], "7");
    let dir = home
        .join("sessions")
        .join("%2Fhome%2Fsomeone%2Fwork%2Frepo.x")
        .join(&written.session);
    let rows = read_lines(&dir.join("chat_history.jsonl"));
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["type"], "user");
    assert_eq!(rows[0]["prompt_index"], 0);
    assert_eq!(
        rows[0]["content"][0]["text"],
        "<user_query>\nFix the parser, please.\n</user_query>"
    );
    assert_eq!(rows[1]["type"], "assistant");
    assert_eq!(
        rows[1]["content"],
        "Done: the parser reads both shapes now."
    );
    assert_eq!(rows[2]["prompt_index"], 1);
    let summary: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join("summary.json")).unwrap())
            .unwrap();
    assert_eq!(summary["info"]["id"], written.session.as_str());
    assert_eq!(summary["info"]["cwd"], "/home/someone/work/repo.x");
    assert_eq!(summary["current_model_id"], "grok-build-2");
    assert_eq!(summary["next_trace_turn"], 2);
    assert!(dir.join("updates.jsonl.lock").is_file());
    written.undo();
    assert!(!dir.exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn muse_gets_the_calls_as_its_own_committed_records() {
    let mut said = said_with_tools();
    said[1].tools[0].failed = true;
    let rows = MuseWriter::rows(&said, &place(Path::new("/x")), "s").unwrap();
    let kinds: Vec<&str> = rows
        .iter()
        .map(|row| row["payload_type"].as_str().unwrap())
        .collect();
    assert_eq!(
        &kinds[..4],
        [
            "runtime.session.metadata",
            "runtime.session.route_facts",
            "runtime.command_intake.received",
            "session.started"
        ]
    );
    assert_eq!(rows[0]["payload"]["record"]["provider_id"], "meta");
    assert_eq!(
        rows[1]["payload"]["record"]["cwd"],
        "/home/someone/work/repo.x"
    );
    // Sequences count from one and the moments never go back.
    for (at, row) in rows.iter().enumerate() {
        assert_eq!(row["sequence"], at + 1);
        assert_eq!(row["stream"], json!({"kind": "session", "id": "s"}));
    }
    let moments: Vec<i64> = rows
        .iter()
        .map(|row| row["recorded_at"].as_i64().unwrap())
        .collect();
    assert!(moments.windows(2).all(|pair| pair[0] < pair[1]));
    let events: Vec<&Value> = rows[4..]
        .iter()
        .map(|row| &row["payload"]["event"])
        .collect();
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds,
        [
            "started",
            "assistant_message_committed",
            "assistant_tool_calls_committed",
            "tool_result_batch_committed",
            "terminal",
            "started",
            "assistant_tool_calls_committed",
            "tool_result_batch_committed",
            "terminal"
        ]
    );
    assert_eq!(events[0]["prompt"], "Fix the parser, please.");
    assert_eq!(events[5]["prompt"], "And the tests?");
    let call = &events[2]["tool_calls"][0];
    assert_eq!(call["name"], "Bash");
    let args: Value = serde_json::from_str(call["args"].as_str().unwrap()).unwrap();
    assert_eq!(args["command"], "cat notes.txt");
    // A call and its result name each other, and the batch names the calls' record.
    assert_eq!(events[3]["results"][0]["tool_call_id"], call["call_id"]);
    assert_eq!(
        events[3]["results"][0]["text"],
        "[The tool call failed.]\nline one\nline two"
    );
    assert_eq!(events[3]["batch_id"], events[2]["message_id"]);
    // Each batch names the record it is carried in, as a session of the tool's own
    // does: its last result's id and place are that record's source id and place.
    for at in [3usize, 7] {
        let row = &rows[4 + at];
        let primary = &row["payload"]["event"]["last_primary"];
        assert_eq!(primary["id"], row["payload"]["source_run_record_id"]);
        assert_eq!(
            primary["sequence"],
            row["payload"]["source_run_record_sequence"]
        );
        assert_ne!(primary["sequence"], 1, "not the run's first record");
    }
    let cut_off = &events[7]["results"][0];
    assert!(cut_off["text"].as_str().unwrap().contains("never returned"));
}

#[test]
fn muse_is_given_a_big_call_input_cut_as_it_is_charged() {
    let mut said = said();
    let mut big = used("big", Some("done"));
    big.input = json!({"command": "x".repeat(RESULT_MOST * 2)});
    said[1].tools = vec![big];
    let rows = MuseWriter::rows(&said, &place(Path::new("/x")), "s").unwrap();
    let call = rows
        .iter()
        .find_map(|row| {
            row["payload"]["event"]["tool_calls"]
                .as_array()
                .and_then(|calls| calls.first())
        })
        .expect("the call is carried");
    let args = call["args"].as_str().unwrap();
    // Cut about as `Said::size` charged it, and still JSON a reader takes.
    assert!(args.len() <= RESULT_MOST + 128, "{} bytes", args.len());
    let parsed: Value = serde_json::from_str(args).unwrap();
    assert!(
        parsed["input"]
            .as_str()
            .unwrap()
            .contains("more bytes of this were cut")
    );
}

#[test]
fn a_muse_session_is_filed_by_its_day_and_reads_back_as_the_conversation() {
    let home = temp("muse");
    let written = MuseWriter.write(&said_with_tools(), &place(&home)).unwrap();
    assert_eq!(written.carried, 4);
    let file = written.files()[0].clone();
    assert_eq!(file.file_name().unwrap(), "session.jsonl");
    let dir = file.parent().unwrap().to_path_buf();
    assert_eq!(dir.file_name().unwrap().to_string_lossy(), written.session);
    // <home>/sessions/<year>/<month>/<day>/<id>/session.jsonl, as its own store is laid out.
    let day = dir.parent().unwrap().file_name().unwrap().to_string_lossy();
    assert_eq!(day.len(), 2);
    assert!(file.starts_with(home.join("sessions")));
    // The Host's own reading of a Muse session finds the conversation in it.
    let log = std::fs::read_to_string(&file).unwrap();
    let turns = clarp_kernel::grok_muse_history::muse(&log);
    let spoken: Vec<(&str, &str)> = turns
        .iter()
        .map(|turn| {
            (
                turn["role"].as_str().unwrap(),
                turn["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        spoken,
        [
            ("user", "Fix the parser, please."),
            ("assistant", "Done: the parser reads both shapes now."),
            ("user", "And the tests?"),
            ("assistant", "")
        ]
    );
    assert_eq!(turns[1]["tools"].as_array().unwrap().len(), 1);
    written.undo();
    assert!(!dir.exists());
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn an_opencode_session_goes_through_its_import() {
    let home = temp("opencode");
    // A stand-in for OpenCode that keeps what it is asked to import.
    let program = home.join("opencode");
    let kept = home.join("imported.json");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\n[ \"$1\" = import ] || exit 2\ncp \"$2\" '{}'\necho \"$OPENCODE_DB\" > '{}'\n",
            kept.display(),
            home.join("db").display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&program).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    std::fs::set_permissions(&program, permissions).unwrap();
    let mut at = place(&home);
    at.program = Some(program.clone());
    let written = OpenCodeWriter.write(&said(), &at).unwrap();
    assert!(written.session.starts_with("ses_"));
    assert_eq!(written.session.len(), 4 + 12 + 14);
    assert!(clarp_kernel::native_session_name(&written.session));
    // Imported into the database of the agent's own OpenCode home.
    assert_eq!(
        std::fs::read_to_string(home.join("db")).unwrap().trim(),
        home.join("opencode.db").display().to_string()
    );
    let export: Value = serde_json::from_str(&std::fs::read_to_string(&kept).unwrap()).unwrap();
    assert_eq!(export["info"]["id"], written.session.as_str());
    assert_eq!(export["info"]["directory"], "/home/someone/work/repo.x");
    let messages = export["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["info"]["role"], "user");
    assert_eq!(messages[1]["info"]["role"], "assistant");
    assert_eq!(messages[1]["parts"][0]["type"], "text");
    assert_eq!(
        messages[1]["parts"][0]["text"],
        "Done: the parser reads both shapes now."
    );
    assert_eq!(
        messages[1]["parts"][0]["messageID"],
        messages[1]["info"]["id"]
    );
    assert_eq!(
        messages[1]["parts"][0]["sessionID"],
        written.session.as_str()
    );
    written.undo();
    // An import that fails is said as a failure to register.
    std::fs::write(&program, "#!/bin/sh\necho 'no database' >&2\nexit 1\n").unwrap();
    let failed = OpenCodeWriter.write(&said(), &at).unwrap_err();
    assert_eq!(failed.stage(), "register");
    assert!(failed.why().contains("no database"), "{failed}");
    std::fs::remove_dir_all(home).unwrap();
}

/// What `opencode export` (1.18.33) wrote of a session `opencode import` took: each
/// answer names the message it answers (`parentID`), which the import requires.
fn genuine_export() -> Value {
    serde_json::from_str(include_str!(
        "../../tests/fixtures/opencode-1.18.33-export.json"
    ))
    .unwrap()
}

fn keys(value: &Value) -> std::collections::BTreeSet<String> {
    value.as_object().unwrap().keys().cloned().collect()
}

#[test]
fn an_opencode_export_has_what_a_genuine_one_has_and_each_answer_its_question() {
    let mut said = said();
    // An answer before anything was asked, and two answers in a row.
    said.insert(
        0,
        Said::new(Role::Assistant, "Before any question.", 1_799_999_999_000),
    );
    said.push(Said::new(Role::Assistant, "Green.", 1_800_000_004_000));
    said.push(Said::new(
        Role::Assistant,
        "Also the docs.",
        1_800_000_005_000,
    ));
    let ours = OpenCodeWriter::export(&said, &place(Path::new("/nowhere")), "ses_x").unwrap();
    let genuine = genuine_export();
    let ours_messages = ours["messages"].as_array().unwrap();
    let roles: Vec<&str> = ours_messages
        .iter()
        .map(|message| message["info"]["role"].as_str().unwrap())
        .collect();
    assert_eq!(
        roles,
        ["user", "assistant", "user", "assistant", "assistant"]
    );
    for role in ["user", "assistant"] {
        let of = |messages: &Value| {
            let message = messages
                .as_array()
                .unwrap()
                .iter()
                .find(|message| message["info"]["role"] == role)
                .unwrap()
                .clone();
            (keys(&message["info"]), keys(&message["parts"][0]))
        };
        let (theirs, their_part) = of(&genuine["messages"]);
        let (ours, our_part) = of(&ours["messages"]);
        assert!(
            theirs.is_subset(&ours),
            "{role}: {theirs:?} not in {ours:?}"
        );
        assert_eq!(their_part, our_part, "{role}");
    }
    // Each answer names the user's message before it, there and here.
    for messages in [&genuine["messages"], &ours["messages"]] {
        let mut asked = None;
        for message in messages.as_array().unwrap() {
            let info = &message["info"];
            if info["role"] == "user" {
                asked = Some(info["id"].clone());
            } else {
                assert_eq!(Some(info["parentID"].clone()), asked, "{info}");
            }
        }
    }
}

/// The real `opencode import` takes what this writer writes, in a home of its own. Run on
/// purpose only: `CLARP_TEST_OPENCODE=1`, with `opencode` on the path.
#[test]
#[ignore = "runs the real opencode"]
fn the_real_opencode_imports_what_is_written() {
    let home = temp("opencode-real");
    let program = PathBuf::from(
        std::env::var("CLARP_OPENCODE_PROGRAM").unwrap_or_else(|_| "opencode".into()),
    );
    let work = home.join("work");
    std::fs::create_dir_all(&work).unwrap();
    // Everything OpenCode keeps goes under the test's home, never the machine's.
    let program_in_home = home.join("opencode-in-home");
    std::fs::write(
        &program_in_home,
        format!(
            "#!/bin/sh\nexport HOME='{h}' XDG_DATA_HOME='{h}/data' XDG_CONFIG_HOME='{h}/config' \
             XDG_CACHE_HOME='{h}/cache' XDG_STATE_HOME='{h}/state'\nexec '{p}' \"$@\"\n",
            h = home.display(),
            p = program.display()
        ),
    )
    .unwrap();
    let mut permissions = std::fs::metadata(&program_in_home).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    std::fs::set_permissions(&program_in_home, permissions).unwrap();
    let mut at = place(&home);
    at.cwd = work.display().to_string();
    at.program = Some(program_in_home);
    let written = OpenCodeWriter.write(&said(), &at).unwrap();
    assert!(written.session.starts_with("ses_"));
    std::fs::remove_dir_all(home).unwrap();
}

#[test]
fn paths_are_encoded_as_grok_names_its_directories() {
    assert_eq!(
        url_encoded("/home/a b/c-d_e.f~"),
        "%2Fhome%2Fa%20b%2Fc-d_e.f~"
    );
}
