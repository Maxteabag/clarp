#[test]
fn a_table_column_is_as_wide_as_its_widest_cell_needs() {
    let row = |cells: &[&str]| cells.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>();
    let rows = vec![row(&["Id", "Description", "x"]), row(&["1", "a long sentence that goes on well past the room a cell has", "y"]), row(&["2"])];
    // The long cell wraps at its room; a short column keeps 3.
    assert_eq!(super::table_columns(&rows), vec![3, 24, 3]);
    let url = row(&["https://example.com/a/very/long/path/that/does/not/break/anywhere"]);
    assert_eq!(super::table_columns(&[url]), vec![32]);
    assert!(super::table_columns(&[]).is_empty());
}

#[test]
fn a_code_fence_tag_reads_as_its_language() {
    assert_eq!(super::language_name("python"), "Python");
    assert_eq!(super::language_name("sh"), "Shell");
    assert_eq!(super::language_name("JSON"), "JSON");
    assert_eq!(super::language_name("rust ignore"), "Rust");
    assert_eq!(super::language_name("elixir"), "Elixir");
    assert_eq!(super::language_name(""), "");
}



/// The explorer's preview and activity lines are one line each: a helper
/// running a multi-line command must not spill over the next chat.
#[test]
fn an_unsent_message_says_so_only_after_the_grace_period() {
    use std::time::Duration;
    assert_eq!(super::send_status_due(Duration::ZERO), Err(super::SEND_STATUS_GRACE));
    assert_eq!(super::send_status_due(Duration::from_millis(1000)), Err(super::SEND_STATUS_GRACE - Duration::from_millis(1000)));
    assert_eq!(super::send_status_due(super::SEND_STATUS_GRACE), Ok(()));
    assert_eq!(super::send_status_due(Duration::from_secs(5)), Ok(()));
}

#[test]
fn a_queued_count_rises_only_after_the_grace_period_and_falls_at_once() {
    use std::time::{Duration, Instant};
    let mut grace = super::QueueGrace::default();
    let start = Instant::now();
    assert_eq!(grace.shown("a", 2, start), (2, None), "a chat's count first seen shows as it is");
    assert_eq!(grace.shown("a", 3, start), (2, Some(super::SEND_STATUS_GRACE)), "a rise waits");
    let later = start + Duration::from_millis(1000);
    assert_eq!(grace.shown("a", 3, later), (2, Some(super::SEND_STATUS_GRACE - Duration::from_millis(1000))));
    assert_eq!(grace.shown("a", 3, start + super::SEND_STATUS_GRACE), (3, None), "and shows once due");
    assert_eq!(grace.shown("a", 0, start + super::SEND_STATUS_GRACE), (0, None), "a fall shows at once");
    assert_eq!(grace.shown("a", 1, start + Duration::from_secs(10)), (0, Some(super::SEND_STATUS_GRACE)), "a new rise waits again");
    assert_eq!(grace.shown("a", 0, start + Duration::from_secs(11)), (0, None), "taken within the grace period: never shown");
}

#[test]
fn explorer_lines_stay_on_one_line() {
    let row = clarp_core::roster::AgentRow {
        session: "jasper".into(),
        name: "Jasper".into(),
        busy: true,
        status_text: "helper: python3 - <<'EOF'\np = 'core/tests/x.rs'\n\tassert_eq!(a, b)".into(),
        last_message: "First line\n\nsecond line".into(),
        ..Default::default()
    };
    let chat = super::chat_row(&row, 0, "", 0);
    assert_eq!(chat.activity.as_str(), "helper: python3 - <<'EOF' p = 'core/tests/x.rs' assert_eq!(a, b)");
    assert_eq!(chat.preview.as_str(), "First line second line");
    let quiet = clarp_core::roster::AgentRow { working_directory: "/state/ws".into(), ..Default::default() };
    assert_eq!(super::chat_row(&quiet, 0, "", 0).preview.as_str(), "No messages yet", "a chat with no message never shows its folder");
}

/// #918: why the agent cannot answer is the row's one status line,
/// ahead of a stall and of the working status; gone, the row is as
/// before.
#[test]
fn the_availability_line_is_the_row_status() {
    let mut row = clarp_core::roster::AgentRow {
        session: "sam".into(),
        busy: true,
        status_text: "Reading files".into(),
        stalled_since: Some(1),
        availability: clarp_core::availability::parse(&serde_json::json!({"state": "busy", "queue_ahead": 25})),
        ..Default::default()
    };
    let clock = clarp_core::availability::Clock::default();
    assert_eq!(super::row_activity(&row, clock), "Busy · 25 messages ahead of you");
    // A state this desktop does not know, without a reason, says nothing.
    row.availability = clarp_core::availability::parse(&serde_json::json!({"state": "napping"}));
    assert_eq!(super::row_activity(&row, clock), clarp_core::stall::ROW_STATUS);
    row.availability = None;
    assert_eq!(super::row_activity(&row, clock), clarp_core::stall::ROW_STATUS);
    row.stalled_since = None;
    assert_eq!(super::row_activity(&row, clock), "Reading files");
}

/// The compact explorer's marks count what the full row's badges count:
/// nothing, a helper (its mirror job and its running child are one), two
/// processes, or both.
#[test]
fn running_work_counts_helpers_and_processes() {
    let row = |jobs, sub_agents, children| crate::ChatRow { jobs, sub_agents, children, ..Default::default() };
    assert_eq!(super::running_work(&row(0, 0, 0), 0), (0, 0), "nothing runs");
    assert_eq!(super::running_work(&row(1, 1, 1), 0), (1, 0), "one helper");
    assert_eq!(super::running_work(&row(0, 0, 0), 1), (1, 0), "one helper listed under the row");
    assert_eq!(super::running_work(&row(2, 0, 0), 0), (0, 2), "two processes");
    assert_eq!(super::running_work(&row(3, 1, 0), 2), (2, 2), "both");
}

use clarp_core::protocol::Message;

/// An agent's reply with code blocks inside a numbered list (a real one,
/// anonymised) must show as Markdown, not fall back to raw plain text.
#[test]
fn a_reply_with_code_inside_a_list_renders_as_markdown() {
    // As the Host sends it: the app cleans the voice tags out on parsing.
    let json = serde_json::json!({"id": "a1", "role": "assistant", "text": include_str!("../../tests/fixtures/nested-code-reply.md")});
    let message = Message::from_json(json.as_object().expect("an object"));
    let presented = clarp_core::presentation::present(&[message], &mut clarp_core::presentation::Settings::default(), None);
    let row = presented.rows.first().expect("the reply is presented");
    let text = if row.body.is_empty() { row.message.text.clone() } else { row.body.clone() };
    let blocks = clarp_engine::blocks::blocks(&text);
    let codes = blocks.iter().filter(|b| matches!(b, clarp_engine::blocks::Block::Code { .. })).count();
    assert_eq!(codes, 2, "both commands are code blocks: {blocks:#?}");
    for block in &blocks {
        if let clarp_engine::blocks::Block::Prose(markdown) = block {
            let parsed = slint::StyledText::from_markdown(markdown);
            assert!(parsed.is_ok(), "Slint parses this prose as Markdown ({:?}):\n{markdown}", parsed.err().map(|e| e.to_string()));
        }
    }
}

/// Bare web addresses become links Slint can parse, in replies and in
/// the user's literal text (escaped punctuation, kept blank lines).
#[test]
fn bare_addresses_parse_as_links() {
    let reply = clarp_engine::blocks::linkify("Raw: https://bare.example/path?x=1. and [guide](https://example.com/guide)");
    assert!(slint::StyledText::from_markdown(&reply).is_ok(), "{reply}");
    let literal = clarp_engine::blocks::literal_with_links("Check https://user.example/page *now*\n\n  1. [x](y) <b> # `c`\n> q").expect("a link");
    let parsed = slint::StyledText::from_markdown(&literal);
    assert!(parsed.is_ok(), "{literal:?}: {:?}", parsed.err().map(|e| e.to_string()));
}

/// A streamed reply's tick re-parses its own row only; the rest of a
/// long chat is reused as it was.
#[test]
fn an_update_rebuilds_only_the_rows_that_changed() {
    let message = |id: &str, role: &str, text: &str, revision: i64| {
        Message::from_json(serde_json::json!({"id": id, "role": role, "text": text, "revision": revision}).as_object().expect("an object"))
    };
    let mut messages: Vec<Message> = (0..30)
        .map(|i| message(&format!("m{i}"), if i % 2 == 0 { "user" } else { "assistant" }, &format!("Row {i} with **bold** and `code`"), i))
        .collect();
    messages.push(message("live", "assistant", "Partial", 31));
    let present = |messages: &[Message]| {
        clarp_core::presentation::present(messages, &mut clarp_core::presentation::Settings::default(), None).rows
    };
    let expanded = std::collections::HashSet::new();
    let mut cache = super::RowCache::default();
    let first = cache.rows(&present(&messages), false, &expanded, "", None, None);
    assert_eq!(cache.built, 31);
    messages[30] = message("live", "assistant", "Partial answer, growing", 32);
    let second = cache.rows(&present(&messages), false, &expanded, "", None, None);
    assert_eq!(cache.built, 32, "one row changed, one row built");
    assert_eq!(second.len(), first.len());
    assert!(first.iter().zip(&second).take(30).all(|(a, b)| a.id == b.id && slint::Model::row_count(&a.blocks) == slint::Model::row_count(&b.blocks)));
    let text = |row: &crate::MessageRow| slint::Model::row_data(&row.blocks, 0).map(|b| b.styled).unwrap_or_default();
    assert_eq!(text(&second[30]), super::styled("Partial answer, growing", false), "the changed row shows its new text");
    cache.rows(&present(&messages), true, &expanded, "", None, None);
    assert_eq!(cache.built, 63, "a presentation setting builds every row again");
}

fn prompt_rows(messages: &[serde_json::Value]) -> Vec<clarp_core::presentation::PresentedRow> {
    let messages: Vec<Message> = messages.iter().map(|m| Message::from_json(m.as_object().expect("an object"))).collect();
    clarp_core::presentation::present(&messages, &mut clarp_core::presentation::Settings::default(), None).rows
}

fn block_kinds(row: &crate::MessageRow) -> Vec<String> {
    slint::Model::iter(&row.blocks).map(|b| b.kind.to_string()).collect()
}

/// Another agent's message shows folded to one line, "Rachel prompted ·
/// <first line>"; its key opens it to the whole message as Markdown.
#[test]
fn an_agents_prompt_is_one_line_until_opened() {
    let rows = prompt_rows(&[serde_json::json!({"id": "u7", "role": "user", "origin": "agent", "sender_name": "Rachel",
        "text": "## Build plan\n\nRun `cargo test` first.\n\n- then report"})]);
    let closed = super::message_row(&rows[0], false, &std::collections::HashSet::new(), "", None);
    assert_eq!(closed.prompt.key, "a2a:u7");
    assert_eq!(closed.prompt.sender, "Rachel");
    assert_eq!(closed.prompt.initial, "R");
    assert_eq!(closed.prompt.line, "Build plan");
    assert!(!closed.prompt.expanded, "folded by default");
    let open = super::message_row(&rows[0], false, &["a2a:u7".to_owned()].into_iter().collect(), "", None);
    assert!(open.prompt.expanded);
    // Consecutive plain prose/list blocks coalesce into one selectable block
    // while still rendering Markdown (headings, bullets, inline code stripped).
    assert_eq!(block_kinds(&open), ["heading", "prose"], "opened, the whole message as Markdown");
    let blocks: Vec<_> = slint::Model::iter(&open.blocks).collect();
    assert_eq!(blocks[0].text.as_str(), "Build plan");
    assert!(blocks[1].text.contains("Run cargo test first.\n\n• then report"), "rendered as Markdown, not literal: {:?}", blocks[1].text);
}

/// The user's own words and the agent's replies are not folded.
#[test]
fn own_messages_and_replies_are_not_prompts() {
    let rows = prompt_rows(&[
        serde_json::json!({"id": "u1", "role": "user", "text": "Hello\nthere"}),
        serde_json::json!({"id": "a1", "role": "assistant", "text": "Hi"}),
    ]);
    for row in &rows {
        let shown = super::message_row(row, false, &std::collections::HashSet::new(), "", None);
        assert_eq!(shown.prompt.key, "", "{}", shown.id);
    }
}

/// Opening a prompt builds its row again (the cache never shows a stale
/// fold); the other rows are reused.
#[test]
fn a_prompts_open_state_is_kept_by_id_through_the_cache() {
    let rows = prompt_rows(&[
        serde_json::json!({"id": "u1", "role": "user", "text": "Hello"}),
        serde_json::json!({"id": "u7", "role": "user", "origin": "agent", "sender_name": "Rachel", "text": "Line one\nLine two"}),
    ]);
    let mut cache = super::RowCache::default();
    let mut expanded = std::collections::HashSet::new();
    assert!(!cache.rows(&rows, false, &expanded, "", None, None)[1].prompt.expanded);
    expanded.insert("a2a:u7".to_owned());
    let open = cache.rows(&rows, false, &expanded, "", None, None);
    assert!(open[1].prompt.expanded, "opened by its key");
    assert_eq!(cache.built, 3, "only the prompt is built again");
    assert!(cache.rows(&rows, false, &expanded, "", None, None)[1].prompt.expanded, "and stays open when presented again");
    expanded.remove("a2a:u7");
    assert!(!cache.rows(&rows, false, &expanded, "", None, None)[1].prompt.expanded, "folds again");
}

/// A live item's row is reused until its entry changes; a streaming
/// message is built again per revealed step, each from the block cache.
#[test]
fn live_rows_are_built_again_only_when_their_entry_changes() {
    use clarp_core::live_present::{Entry, Kind};
    let mut cache = super::RowCache::default();
    let tool = Entry { key: "live:cl:t1".into(), kind: Kind::Tool, status: "running".into(), title: "Running npm test".into(), meta: "0:01".into(), rev: 1, ..Entry::default() };
    cache.live_row(&tool);
    cache.live_row(&tool);
    assert_eq!(cache.built, 1, "an unchanged entry reuses its row");
    let ticked = Entry { meta: "0:02".into(), ..tool.clone() };
    assert_eq!(cache.live_row(&ticked).live.meta, "0:02");
    assert_eq!(cache.built, 2, "a ticking elapsed time builds it again");
    let message = Entry { key: "live:cl:m".into(), kind: Kind::Message, text: "First.\n\nSecond".into(), rev: 3, ..Entry::default() };
    let row = cache.live_row(&message);
    assert_eq!(slint::Model::row_count(&row.blocks), 1);
    assert_eq!(slint::Model::row_data(&row.blocks, 0).unwrap().text.as_str(), "First.\n\nSecond");
    cache.keep_live(&["live:cl:m"].into_iter().collect());
    cache.live_row(&ticked);
    assert_eq!(cache.built, 4, "a dropped row is built afresh");
}

/// The Host's resolved-decision prompt (origin automation, role user)
/// shows as its receipt: no protocol line reaches the chat.
#[test]
fn a_resolved_decision_shows_as_its_receipt_not_the_prompt() {
    let text = "[Clarp decision resolved]\nDecision ID: dec-7\nArtifact ID: art-42\nResolved by: user\nQuestion: Deploy to production?\nContext: CI is green.\nReference: \nPayload: {}\nThe user rejected this exact action: Deploy to production? Do not perform it or a broader version of it.";
    let messages = [Message::from_json(serde_json::json!({"id": "m1", "role": "user", "origin": "automation", "text": text}).as_object().unwrap())];
    let rows = clarp_core::presentation::present(&messages, &mut clarp_core::presentation::Settings::default(), None).rows;
    let row = super::message_row(&rows[0], false, &Default::default(), "", None);
    assert_eq!(row.author, "user");
    assert_eq!(slint::Model::row_count(&row.blocks), 0, "no prompt text");
    assert_eq!(row.receipt.key, "receipt:m1");
    assert_eq!(row.receipt.question, "Deploy to production?");
    assert_eq!((row.receipt.outcome.as_str(), row.receipt.tone.as_str(), row.receipt.mark.as_str()), ("Declined", "danger", "✕"));
    assert_eq!(row.receipt.artifact_id, "art-42");
    assert_eq!(row.receipt.kind, "DECISION");
    let plain = [Message::from_json(serde_json::json!({"id": "m2", "role": "user", "text": "The user chose: accepted."}).as_object().unwrap())];
    let rows = clarp_core::presentation::present(&plain, &mut clarp_core::presentation::Settings::default(), None).rows;
    assert_eq!(super::message_row(&rows[0], false, &Default::default(), "", None).receipt.key, "", "the user's own words stay a message");
}

/// A reply that was only spoken markup shows nothing, not its tags.
#[test]
fn coalesce_plain_prose_merges_paragraphs_and_lists_without_merging_links_or_code() {
    let md = "First line.\n\nSecond line:\n- Bullet one\n- Bullet two\n\nClosing line.\n\n```rs\nlet x = 1;\n```\n\nSee https://example.com here.\n\nAfter link.";
    let raw: Vec<_> = clarp_engine::blocks::blocks(md)
        .iter()
        .map(|b| super::message_block(b, false))
        .collect();
    let merged = super::coalesce_plain_prose(raw);
    assert_eq!(merged.len(), 4, "plain prose+bullets, code, link prose, plain prose");
    assert_eq!(merged[0].kind, "prose");
    assert!(merged[0].plain);
    assert!(merged[0].text.contains("First line.\n\nSecond line:"));
    assert!(merged[0].text.contains("• Bullet one\n• Bullet two"));
    assert!(merged[0].text.contains("\n\nClosing line."));
    assert_eq!(merged[1].kind, "code");
    assert_eq!(merged[2].kind, "prose");
    assert!(!merged[2].plain);
    assert_eq!(merged[3].kind, "prose");
    assert!(merged[3].plain);
}

#[test]
fn a_reply_of_voice_markup_only_shows_no_tags() {
    let messages = [Message::from_json(serde_json::json!({"id": "a1", "role": "assistant", "text": "<speak><vox>um</vox> <break time=\"350ms\"/></speak>", "tools": [{"name": "Read"}]}).as_object().unwrap())];
    let rows = clarp_core::presentation::present(&messages, &mut clarp_core::presentation::Settings::default(), None).rows;
    let row = super::message_row(&rows[0], true, &Default::default(), "", None);
    assert_eq!(slint::Model::row_count(&row.blocks), 0, "the raw text is never the fallback");
}

#[test]
fn reuse_message_row_models_preserves_blocks_and_updates_tail_in_place() {
    use clarp_core::live_present::{Entry, Kind};
    use slint::Model;

    let e1 = Entry {
        key: "live:stream".into(),
        kind: Kind::Message,
        status: "running".into(),
        text: "```rs\nfn a() {}\n```\n\nGrowing".into(),
        rev: 1,
        ..Entry::default()
    };
    let prev = crate::live_view::row(&e1, crate::live_view::message_blocks(&e1.text));
    let original_blocks = prev.blocks.clone();
    assert_eq!(original_blocks.row_count(), 2);

    let e2 = Entry {
        text: "```rs\nfn a() {}\n```\n\nGrowing faster now".into(),
        rev: 2,
        ..e1
    };
    let mut next = crate::live_view::row(&e2, crate::live_view::message_blocks(&e2.text));
    assert_ne!(next.blocks, original_blocks, "fresh row allocates a distinct ModelRc");
    assert!(super::reuse_message_row_models(&prev, &mut next));
    assert_eq!(next.blocks, original_blocks, "blocks ModelRc pointer identity stays preserved");
    assert_eq!(original_blocks.row_data(0).unwrap().kind, "code");
    assert_eq!(original_blocks.row_data(1).unwrap().text.as_str(), "Growing faster now");

    // A running tool whose elapsed clock ticks keeps its shimmer letters handle.
    let t1 = Entry {
        key: "live:tool".into(),
        kind: Kind::Tool,
        status: "running".into(),
        title: "Running check".into(),
        meta: "0:01".into(),
        rev: 1,
        ..Entry::default()
    };
    let prev_tool = crate::live_view::row(&t1, Vec::new());
    let original_letters = prev_tool.live.letters.clone();
    let t2 = Entry { meta: "0:02".into(), rev: 2, ..t1 };
    let mut next_tool = crate::live_view::row(&t2, Vec::new());
    assert!(!super::reuse_message_row_models(&prev_tool, &mut next_tool));
    assert_eq!(next_tool.live.letters, original_letters);
}

#[test]
fn autolinks_inline_code_urls_and_angle_tags_stay_clickable() {
    let (st1, plain1) = super::markdown::styled_and_plain("See <https://example.com/a> now", false);
    assert!(!plain1, "angle-bracket autolink must not render as plain TextInput");
    assert!(i_slint_core::styled_text::get_raw_text(&st1).contains("https://example.com/a"));

    let (st2, plain2) = super::markdown::styled_and_plain("Pod Org: `https://example-host.tail0000.ts.net/pod-org` live", false);
    assert!(!plain2, "standalone URL inside inline code must stay clickable");
    assert!(i_slint_core::styled_text::get_raw_text(&st2).contains("https://example-host.tail0000.ts.net/pod-org"));

    let (st3, plain3) = super::markdown::styled_and_plain("Pass <agent> to [docs](https://docs.example.com) or https://example.com/b", false);
    assert!(!plain3, "paragraph with unsupported <tag> must keep links clickable");
    let raw3 = i_slint_core::styled_text::get_raw_text(&st3);
    assert!(raw3.contains("<agent>") && raw3.contains("docs") && raw3.contains("https://example.com/b"));
    assert!(!raw3.contains("[docs]("), "markdown link must be parsed, not fallen back to raw text");
}

#[test]
fn sync_rows_updates_streaming_tail_block_in_place_without_replacing_outer_row() {
    use slint::{Model, VecModel};

    let m1 = [Message::from_json(
        serde_json::json!({"id": "m-stream", "role": "assistant", "text": "Hello"})
            .as_object()
            .unwrap(),
    )];
    let p1 = clarp_core::presentation::present(
        &m1,
        &mut clarp_core::presentation::Settings::default(),
        None,
    )
    .rows;
    let row1 = super::message_row(&p1[0], false, &Default::default(), "", None);
    let original_blocks = row1.blocks.clone();
    let model = VecModel::from(vec![row1]);
    let mut shown = vec![(p1[0].clone(), false, "sig-1".to_owned(), "m-stream".to_owned())];

    let m2 = [Message::from_json(
        serde_json::json!({"id": "m-stream", "role": "assistant", "text": "Hello world streaming"})
            .as_object()
            .unwrap(),
    )];
    let p2 = clarp_core::presentation::present(
        &m2,
        &mut clarp_core::presentation::Settings::default(),
        None,
    )
    .rows;
    let row2 = super::message_row(&p2[0], false, &Default::default(), "", None);
    let fresh = vec![(p2[0].clone(), false, "sig-2".to_owned(), "m-stream".to_owned())];

    let mut nested_notified = Vec::new();
    let (removed, inserted, updated) = super::sync_rows(
        &model,
        &mut shown,
        fresh,
        vec![row2],
        |id| nested_notified.push(id.to_owned()),
    );
    assert_eq!((removed, inserted, updated), (0, 0, 1));
    assert_eq!(nested_notified, vec!["m-stream".to_owned()]);
    assert_eq!(model.row_data(0).unwrap().blocks, original_blocks);
    assert_eq!(
        original_blocks.row_data(0).unwrap().text.as_str(),
        "Hello world streaming"
    );
}

