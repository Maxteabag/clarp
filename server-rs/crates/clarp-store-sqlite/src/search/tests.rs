#![allow(clippy::unwrap_used, clippy::expect_used)]

use rusqlite::{Connection, params};

use super::reader::not_yet;
use super::*;

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn index() -> (SearchIndex, Scratch) {
    let unique = format!(
        "clarp-search-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    let (index, anew) = SearchIndex::open(&dir.join("search.db")).unwrap();
    assert!(!anew);
    (index, Scratch(dir))
}

fn row(id: &str, ts_ms: i64, revision: u64, text: &str) -> Row {
    Row {
        row_id: id.to_string(),
        role: "user".to_string(),
        ts_ms,
        revision,
        text: text.to_string(),
    }
}

fn mark(revision: u64) -> Mark {
    Mark {
        revision,
        ..Mark::default()
    }
}

fn agents(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| name.to_string()).collect()
}

fn ids(index: &mut SearchIndex, words: &str, allowed: &[&str]) -> Vec<String> {
    let allowed = agents(allowed);
    index
        .search(Asked {
            words,
            agents: &allowed,
            limit: 50,
            before: None,
            whole: Whole::Not,
        })
        .unwrap()
        .hits
        .into_iter()
        .map(|hit| hit.row_id)
        .collect()
}

#[test]
fn a_row_is_found_by_its_words_newest_first_and_marked() {
    let (mut index, _scratch) = index();
    let rows = [
        row("m1", 1_000, 1, "Shall we meet in Oslo on Friday?"),
        row("m2", 2_000, 2, "The train to Bergen leaves at nine."),
        row("m3", 3_000, 3, "Oslo it is, then."),
    ];
    index.apply("a1", &rows, &mark(3)).unwrap();
    assert_eq!(ids(&mut index, "oslo", &["a1"]), ["m3", "m1"]);
    assert_eq!(ids(&mut index, "Oslo friday", &["a1"]), ["m1"]);
    assert!(ids(&mut index, "stockholm", &["a1"]).is_empty());
    let allowed = agents(&["a1"]);
    let found = index
        .search(Asked {
            words: "bergen",
            agents: &allowed,
            limit: 10,
            before: None,
            whole: Whole::Not,
        })
        .unwrap();
    let hit = &found.hits[0];
    assert!(hit.parts.contains(&("Bergen".to_string(), true)));
    assert!(
        hit.parts
            .iter()
            .any(|(text, on)| !on && text.contains("train"))
    );
    assert_eq!(
        (hit.agent_id.as_str(), hit.ts_ms, hit.revision),
        ("a1", 2_000, 2)
    );
}

#[test]
fn norwegian_words_are_found_with_and_without_their_accents_and_by_their_start() {
    let (mut index, _scratch) = index();
    let rows = [
        row("n1", 1, 1, "Vi tar møtet på kontoret i Trondheim."),
        row("n2", 2, 2, "Blåbærsyltetøy står i kjøleskapet."),
        row("n3", 3, 3, "Café au lait, s'il vous plaît."),
    ];
    index.apply("a1", &rows, &mark(3)).unwrap();
    assert_eq!(ids(&mut index, "møte", &["a1"]), ["n1"]);
    assert_eq!(ids(&mut index, "pa kontoret", &["a1"]), ["n1"]);
    assert_eq!(ids(&mut index, "på", &["a1"]), ["n1"]);
    assert_eq!(ids(&mut index, "blåbær", &["a1"]), ["n2"]);
    assert_eq!(ids(&mut index, "KJØLESKAPET", &["a1"]), ["n2"]);
    assert_eq!(ids(&mut index, "cafe", &["a1"]), ["n3"]);
    assert_eq!(ids(&mut index, "trondheim", &["a1"]), ["n1"]);
}

#[test]
fn a_newer_revision_replaces_the_words_and_an_older_one_changes_nothing() {
    let (mut index, _scratch) = index();
    index
        .apply(
            "a1",
            &[row("r1", 1, 5, "first draft about apples")],
            &mark(5),
        )
        .unwrap();
    index
        .apply(
            "a1",
            &[row("r1", 1, 9, "final answer about pears")],
            &mark(9),
        )
        .unwrap();
    assert!(ids(&mut index, "apples", &["a1"]).is_empty());
    assert_eq!(ids(&mut index, "pears", &["a1"]), ["r1"]);
    // A page read again from before (a backfill behind a live update) is older: kept out.
    index
        .apply(
            "a1",
            &[row("r1", 1, 5, "first draft about apples")],
            &mark(9),
        )
        .unwrap();
    assert!(ids(&mut index, "apples", &["a1"]).is_empty());
    assert_eq!(index.marks().unwrap()["a1"].revision, 9);
}

#[test]
fn a_row_whose_words_are_gone_leaves_the_index() {
    let (mut index, _scratch) = index();
    index
        .apply("a1", &[row("w1", 1, 1, "a message about kites")], &mark(1))
        .unwrap();
    index
        .apply("a1", &[row("w1", 1, 2, "  ")], &mark(2))
        .unwrap();
    assert!(ids(&mut index, "kites", &["a1"]).is_empty());
    // And an empty row is never kept at all.
    index.apply("a1", &[row("w2", 2, 3, "")], &mark(3)).unwrap();
    let held: i64 = index
        .db
        .query_row("SELECT count(*) FROM hit", [], |row| row.get(0))
        .unwrap();
    assert_eq!(held, 0);
}

#[test]
fn a_forgotten_agent_is_never_found_again_and_others_stay() {
    let (mut index, _scratch) = index();
    index
        .apply(
            "gone",
            &[row("g1", 1, 1, "secret plans for lunch")],
            &mark(1),
        )
        .unwrap();
    index
        .apply(
            "kept",
            &[row("k1", 2, 1, "public plans for lunch")],
            &mark(1),
        )
        .unwrap();
    index.forget("gone").unwrap();
    assert_eq!(ids(&mut index, "lunch", &["gone", "kept"]), ["k1"]);
    assert!(!index.marks().unwrap().contains_key("gone"));
    let words: i64 = index
        .db
        .query_row(
            "SELECT count(*) FROM words WHERE words MATCH 'secret'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(words, 0, "its words are gone from the full-text table too");
}

#[test]
fn only_the_agents_asked_for_are_searched() {
    let (mut index, _scratch) = index();
    index
        .apply("open", &[row("o1", 1, 1, "the harbour at dawn")], &mark(1))
        .unwrap();
    index
        .apply("bound", &[row("b1", 2, 1, "the harbour at dusk")], &mark(1))
        .unwrap();
    assert_eq!(ids(&mut index, "harbour", &["open"]), ["o1"]);
    assert!(ids(&mut index, "harbour", &[]).is_empty());
    assert_eq!(ids(&mut index, "harbour", &["open", "bound"]), ["b1", "o1"]);
}

#[test]
fn pages_follow_one_another_without_a_gap_or_a_repeat() {
    let (mut index, _scratch) = index();
    // Two rows share a time: the id orders them.
    let rows: Vec<Row> = (0..7)
        .map(|n| row(&format!("p{n}"), 1_000 + (n / 2), n as u64 + 1, "page me"))
        .collect();
    index.apply("a1", &rows, &mark(7)).unwrap();
    let allowed = agents(&["a1"]);
    let mut seen = Vec::new();
    let mut before: Option<String> = None;
    loop {
        let found = index
            .search(Asked {
                words: "page",
                agents: &allowed,
                limit: 3,
                before: before.as_deref(),
                whole: Whole::Not,
            })
            .unwrap();
        assert!(found.hits.len() <= 3);
        seen.extend(found.hits.into_iter().map(|hit| hit.row_id));
        match found.next {
            Some(next) => before = Some(next),
            None => break,
        }
    }
    assert_eq!(seen, ["p6", "p5", "p4", "p3", "p2", "p1", "p0"]);
}

#[test]
fn a_chat_is_told_how_many_rows_match_and_where_each_stands_oldest_first() {
    let (mut index, _scratch) = index();
    let rows = [
        row("c1", 1_000, 1, "Oslo first"),
        row("c2", 2_000, 2, "nothing here"),
        // Two rows of one millisecond: in the order they were kept.
        row("c3", 3_000, 3, "Oslofjorden second"),
        row("c4", 3_000, 4, "oslo third"),
    ];
    index.apply("chat", &rows, &mark(4)).unwrap();
    index
        .apply("other", &[row("x1", 2_500, 1, "Oslo elsewhere")], &mark(1))
        .unwrap();
    let allowed = agents(&["chat"]);
    let asked = Asked {
        words: "oslo",
        agents: &allowed,
        limit: 1,
        before: None,
        whole: Whole::Positions,
    };
    let found = index.search(asked).unwrap();
    // The page is as without positions: the newest hit, and a cursor.
    assert_eq!(found.hits.len(), 1);
    assert_eq!(found.hits[0].row_id, "c4");
    assert!(found.next.is_some());
    assert_eq!(found.whole.total(), Some(3));
    assert!(!found.whole.truncated());
    let Matched::Positions { newest, .. } = found.whole else {
        panic!("{:?}", found.whole);
    };
    let ids: Vec<&str> = newest.iter().map(|p| p.row_id.as_str()).collect();
    assert_eq!(ids, ["c1", "c3", "c4"]);
    assert_eq!((newest[0].revision, newest[0].ts_ms), (1, 1_000));

    let counted = index
        .search(Asked {
            whole: Whole::Count,
            ..asked
        })
        .unwrap();
    assert_eq!(counted.whole, Matched::Count(3));
    let plain = index
        .search(Asked {
            whole: Whole::Not,
            ..asked
        })
        .unwrap();
    assert_eq!(plain.whole, Matched::Not);
    let none = index
        .search(Asked {
            agents: &[],
            ..asked
        })
        .unwrap();
    assert_eq!(
        none.whole,
        Matched::Positions {
            total: 0,
            newest: Vec::new()
        }
    );
}

#[test]
fn rows_of_one_millisecond_read_newest_page_first_stand_in_chat_order() {
    let (mut index, _scratch) = index();
    // A conversation brought whole, stamped with one time, read as history is: its newest
    // page first, then the page before.
    let newer = [row("b3", 7_000, 3, "kayak"), row("b4", 7_000, 4, "kayak")];
    let older = [row("b1", 7_000, 1, "kayak"), row("b2", 7_000, 2, "kayak")];
    index.apply("brought", &newer, &mark(4)).unwrap();
    index.apply("brought", &older, &mark(4)).unwrap();
    let allowed = agents(&["brought"]);
    let found = index
        .search(Asked {
            words: "kayak",
            agents: &allowed,
            limit: 5,
            before: None,
            whole: Whole::Positions,
        })
        .unwrap();
    let Matched::Positions { newest, .. } = found.whole else {
        panic!("{:?}", found.whole);
    };
    let ids: Vec<&str> = newest.iter().map(|p| p.row_id.as_str()).collect();
    assert_eq!(ids, ["b1", "b2", "b3", "b4"]);
}

#[test]
fn more_rows_of_one_millisecond_than_positions_keep_the_newest_in_chat_order() {
    let (mut index, _scratch) = index();
    let count = MOST_POSITIONS + 5;
    // Brought whole with one time, read newest page first: the index numbers the oldest
    // rows last.
    let rows: Vec<Row> = (1..=count)
        .map(|n| row(&format!("w{n}"), 9_000, n as u64, "canoe"))
        .collect();
    let split = count - 1_000;
    index
        .apply("whole", &rows[split..], &mark(count as u64))
        .unwrap();
    index
        .apply("whole", &rows[..split], &mark(count as u64))
        .unwrap();
    let allowed = agents(&["whole"]);
    let found = index
        .search(Asked {
            words: "canoe",
            agents: &allowed,
            limit: 5,
            before: None,
            whole: Whole::Positions,
        })
        .unwrap();
    assert_eq!(found.whole.total(), Some(count as u64));
    assert!(found.whole.truncated());
    let Matched::Positions { newest, .. } = found.whole else {
        panic!("{:?}", found.whole);
    };
    let revisions: Vec<u64> = newest.iter().map(|at| at.revision).collect();
    let expected: Vec<u64> = (6..=count as u64).collect();
    assert_eq!(revisions, expected);
}

#[test]
fn a_chat_with_more_matches_than_positions_keeps_the_newest() {
    let (mut index, _scratch) = index();
    let extra = 5;
    let rows: Vec<Row> = (0..MOST_POSITIONS + extra)
        .map(|n| row(&format!("r{n}"), 1_000 + n as i64, n as u64 + 1, "lots"))
        .collect();
    index
        .apply("busy", &rows, &mark(rows.len() as u64))
        .unwrap();
    let allowed = agents(&["busy"]);
    let found = index
        .search(Asked {
            words: "lots",
            agents: &allowed,
            limit: 5,
            before: None,
            whole: Whole::Positions,
        })
        .unwrap();
    assert_eq!(found.whole.total(), Some((MOST_POSITIONS + extra) as u64));
    assert!(found.whole.truncated());
    let Matched::Positions {
        newest: positions, ..
    } = found.whole
    else {
        panic!("{:?}", found.whole);
    };
    assert_eq!(positions.len(), MOST_POSITIONS);
    assert_eq!(positions[0].row_id, format!("r{extra}"));
    assert_eq!(
        positions.last().unwrap().row_id,
        format!("r{}", MOST_POSITIONS + extra - 1)
    );
}

#[test]
fn nothing_to_search_for_and_a_strange_cursor_are_refused_in_words() {
    let (index, _scratch) = index();
    let allowed = agents(&["a1"]);
    let asked = |words, before| Asked {
        words,
        agents: &allowed,
        limit: 5,
        before,
        whole: Whole::Not,
    };
    assert!(matches!(
        index.search(asked("  \"?! ", None)),
        Err(SearchError::Asked(_))
    ));
    assert!(matches!(
        index.search(asked("oslo", Some("yesterday"))),
        Err(SearchError::Asked(_))
    ));
}

#[test]
fn what_is_typed_cannot_break_out_of_its_terms() {
    assert_eq!(fts_query("oslo"), Some("\"oslo\"*".to_string()));
    assert_eq!(
        fts_query("a\"b OR NOT c*"),
        Some("\"ab\"* \"OR\"* \"NOT\"* \"c*\"*".to_string())
    );
    let (mut index, _scratch) = index();
    index
        .apply("a1", &[row("x1", 1, 1, "NEAR(one two) or not")], &mark(1))
        .unwrap();
    // Operators of FTS5 typed by a user are words like any other.
    assert_eq!(ids(&mut index, "NEAR( or not", &["a1"]), ["x1"]);
    assert_eq!(ids(&mut index, "\" OR \"", &["a1"]), ["x1"]);
}

#[test]
fn a_text_cannot_forge_a_mark() {
    let (mut index, _scratch) = index();
    let forged = format!("look {OPEN}here{CLOSE} at the comet");
    index
        .apply("a1", &[row("f1", 1, 1, &forged)], &mark(1))
        .unwrap();
    let allowed = agents(&["a1"]);
    let found = index
        .search(Asked {
            words: "comet",
            agents: &allowed,
            limit: 5,
            before: None,
            whole: Whole::Not,
        })
        .unwrap();
    let marked: Vec<&str> = found.hits[0]
        .parts
        .iter()
        .filter(|(_, on)| *on)
        .map(|(text, _)| text.as_str())
        .collect();
    assert_eq!(marked, ["comet"]);
}

#[test]
fn a_search_says_partial_while_an_agent_asked_for_is_not_wholly_read() {
    let (mut index, _scratch) = index();
    let partial = |index: &mut SearchIndex, allowed: &[&str]| {
        let allowed = agents(allowed);
        index
            .search(Asked {
                words: "tea",
                agents: &allowed,
                limit: 5,
                before: None,
                whole: Whole::Not,
            })
            .unwrap()
            .partial
    };
    // Never read at all.
    assert!(partial(&mut index, &["a1"]));
    let begun = Mark {
        revision: 1,
        older_than: Some("t1".to_string()),
        ..Mark::default()
    };
    index
        .apply("a1", &[row("t1", 1, 1, "tea")], &begun)
        .unwrap();
    assert!(partial(&mut index, &["a1"]));
    let done = Mark {
        complete: true,
        ..begun
    };
    index.apply("a1", &[], &done).unwrap();
    assert!(!partial(&mut index, &["a1"]));
    assert!(partial(&mut index, &["a1", "a2"]));
    assert!(!partial(&mut index, &[]));
}

#[test]
fn marks_are_kept_with_the_rows_and_read_back() {
    let (mut index, _scratch) = index();
    let kept = Mark {
        revision: 42 << 20,
        begins_after: 3 << 20,
        older_than: Some("m9".to_string()),
        complete: false,
    };
    index.apply("a1", &[], &kept).unwrap();
    assert_eq!(index.marks().unwrap()["a1"], kept);
}

#[test]
fn a_damaged_file_is_thrown_away_and_the_index_begins_anew() {
    let (index, scratch) = index();
    drop(index);
    let path = scratch.0.join("search.db");
    for side in SIDE_FILES {
        let mut name = path.as_os_str().to_owned();
        name.push(side);
        let _ = std::fs::remove_file(std::path::PathBuf::from(name));
    }
    std::fs::write(
        &path,
        b"this is not what the index writes, and is long enough",
    )
    .unwrap();
    let (mut index, anew) = SearchIndex::open(&path).unwrap();
    assert!(anew);
    assert!(index.marks().unwrap().is_empty());
    index
        .apply("a1", &[row("d1", 1, 1, "fresh start")], &mark(1))
        .unwrap();
    assert_eq!(ids(&mut index, "fresh", &["a1"]), ["d1"]);
}

#[test]
fn a_reader_reads_only_and_finds_nothing_before_the_index_is_made() {
    let (index, scratch) = index();
    assert!(
        SearchReader::open(&scratch.0.join("absent.db"))
            .unwrap()
            .is_none()
    );
    let reader = SearchReader::open(&scratch.0.join("search.db"))
        .unwrap()
        .unwrap();
    assert!(reader.db.execute("DELETE FROM agent", []).is_err());
    drop(index);
}

#[test]
fn a_search_before_the_tables_are_made_answers_partial_and_no_error() {
    let (_index, scratch) = index();
    let allowed = agents(&["a1"]);
    let asked = Asked {
        words: "kites",
        agents: &allowed,
        limit: 5,
        before: None,
        whole: Whole::Not,
    };
    // A file with nothing in it yet, as the writer's open has just made it.
    let empty = scratch.0.join("empty.db");
    std::fs::write(&empty, b"").unwrap();
    let reader = SearchReader::open(&empty).unwrap().unwrap();
    assert_eq!(reader.search(asked).unwrap(), not_yet());
    // A database with some tables but not the index's.
    let other = scratch.0.join("other.db");
    Connection::open(&other)
        .unwrap()
        .execute_batch("CREATE TABLE hit (id INTEGER PRIMARY KEY)")
        .unwrap();
    let reader = SearchReader::open(&other).unwrap().unwrap();
    assert_eq!(reader.search(asked).unwrap(), not_yet());
    // What is asked wrongly is still refused in words.
    let wrong = Asked {
        words: "  ",
        ..asked
    };
    assert!(matches!(reader.search(wrong), Err(SearchError::Asked(_))));
}

#[test]
fn agents_are_listed_for_sqlite_as_json_whatever_their_signs() {
    assert_eq!(json_list(&[]), "[]");
    let odd = vec!["a\"b".to_string(), "c\\d".to_string(), "e\u{1}".to_string()];
    assert_eq!(json_list(&odd), r#"["a\"b","c\\d","e\u0001"]"#);
}

/// What the index costs at the size of a real Host's history (632 agents, about 300 000
/// rows, about 215 MB of words), on generated words only. Run by hand, in release:
/// `cargo test --release -p clarp-store-sqlite --lib -- --ignored --nocapture measure`.
#[test]
#[ignore = "a measurement, run by hand"]
fn measure_an_index_of_a_large_hosts_size() {
    const AGENTS: usize = 632;
    const ROWS: usize = 300_000;
    const BYTES: usize = 215_000_000;
    const PAGE: usize = 200;
    const PACE_MS: f64 = 250.0;
    let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    // A vocabulary of made-up words whose use falls off as in speech: a few very common.
    let syllables = [
        "ka", "lo", "mi", "ne", "su", "ta", "ri", "vo", "be", "ø", "på", "en",
    ];
    let mut vocabulary: Vec<String> = ["the", "and", "to", "of", "a", "er", "og", "det"]
        .iter()
        .map(|word| word.to_string())
        .collect();
    while vocabulary.len() < 20_000 {
        let length = 2 + (next() % 3) as usize;
        let word: String = (0..length)
            .map(|_| syllables[(next() % syllables.len() as u64) as usize])
            .collect();
        vocabulary.push(word);
    }
    let per_row = BYTES / ROWS;
    let (index, scratch) = index();
    let path = scratch.0.join("search.db");
    let mut index = index;
    let mut row_number = 0_usize;
    let mut slowest = std::time::Duration::ZERO;
    let mut pages = 0_usize;
    let started = std::time::Instant::now();
    for agent in 0..AGENTS {
        let agent_id = format!("agent-{agent:04}");
        let rows_here = ROWS / AGENTS + usize::from(agent < ROWS % AGENTS);
        let mut written = 0;
        while written < rows_here {
            let mut page = Vec::with_capacity(PAGE);
            for _ in 0..PAGE.min(rows_here - written) {
                let mut text = String::with_capacity(per_row + 16);
                while text.len() < per_row {
                    // Zipf-like: the square of a uniform draw favours the first words.
                    let draw = (next() % 1_000_000) as f64 / 1_000_000.0;
                    let at = (draw * draw * draw * vocabulary.len() as f64) as usize;
                    text.push_str(&vocabulary[at.min(vocabulary.len() - 1)]);
                    text.push(' ');
                }
                if row_number % 40_000 == 7 {
                    text.push_str("Zanzibarquest");
                }
                page.push(row(
                    &format!("r-{row_number}"),
                    1_700_000_000_000 + row_number as i64 * 1_000,
                    row_number as u64 + 1,
                    &text,
                ));
                row_number += 1;
                written += 1;
            }
            let one = std::time::Instant::now();
            let mark = Mark {
                revision: row_number as u64,
                begins_after: 0,
                older_than: page.first().map(|row| row.row_id.clone()),
                complete: written >= rows_here,
            };
            index.apply(&agent_id, &page, &mark).unwrap();
            slowest = slowest.max(one.elapsed());
            pages += 1;
        }
    }
    let writing = started.elapsed();
    // One long chat besides: a tenth of the rows, the newest.
    const LONG: usize = ROWS / 10;
    let mut written = 0;
    while written < LONG {
        let page: Vec<Row> = (0..PAGE.min(LONG - written))
            .map(|_| {
                let mut text = String::with_capacity(per_row + 16);
                while text.len() < per_row {
                    let draw = (next() % 1_000_000) as f64 / 1_000_000.0;
                    let at = (draw * draw * draw * vocabulary.len() as f64) as usize;
                    text.push_str(&vocabulary[at.min(vocabulary.len() - 1)]);
                    text.push(' ');
                }
                row_number += 1;
                written += 1;
                row(
                    &format!("r-{row_number}"),
                    1_700_000_000_000 + row_number as i64 * 1_000,
                    row_number as u64,
                    &text,
                )
            })
            .collect();
        let mark = Mark {
            revision: row_number as u64,
            complete: written >= LONG,
            ..Mark::default()
        };
        index.apply("agent-long", &page, &mark).unwrap();
    }
    index
        .db
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
        .unwrap();
    let size = std::fs::metadata(&path).unwrap().len();
    let all: Vec<String> = (0..AGENTS)
        .map(|agent| format!("agent-{agent:04}"))
        .collect();
    let reader = SearchReader::open(&path).unwrap().unwrap();
    let time = |words: &str, all: &[String]| {
        let mut found = 0;
        let started = std::time::Instant::now();
        for _ in 0..5 {
            found = reader
                .search(Asked {
                    words,
                    agents: all,
                    limit: 20,
                    before: None,
                    whole: Whole::Not,
                })
                .unwrap()
                .hits
                .len();
        }
        (started.elapsed() / 5, found)
    };
    let per_page = writing / pages as u32;
    let paced_s = pages as f64 * PACE_MS.max(per_page.as_secs_f64() * 1000.0) / 1000.0;
    println!(
        "rows {row_number}, agents {AGENTS}, pages {pages}, words ~{} MB",
        BYTES / 1_000_000
    );
    println!("index {:.1} MB after a checkpoint", size as f64 / 1e6);
    println!(
        "writing without pauses {:.1} s, {:.1} ms a page on average, slowest {:.1} ms",
        writing.as_secs_f64(),
        per_page.as_secs_f64() * 1000.0,
        slowest.as_secs_f64() * 1000.0
    );
    println!("backfill at one page per {PACE_MS} ms: {:.0} s", paced_s);
    for words in ["the", "og", "zanzibarquest", "the og", "ka"] {
        let (took, found) = time(words, &all);
        println!(
            "search {words:?}: {:.1} ms, {found} hits",
            took.as_secs_f64() * 1000.0
        );
    }
    // The worst case: a common word in the one chat whose rows are the oldest of all, so
    // every newer match is walked past.
    let oldest = vec!["agent-0000".to_string()];
    for words in ["the", "zanzibarquest"] {
        let (took, found) = time(words, &oldest);
        println!(
            "search {words:?} in the oldest chat alone: {:.1} ms, {found} hits",
            took.as_secs_f64() * 1000.0
        );
    }
    // One chat's matches, as its search bar asks them: walking every match and keeping
    // the chat's, against the chat's rows among the matches found once, over a short old
    // chat and the long new one, for a common word, a one-letter start, a short start of
    // many words and a rare one. (A look per row of the chat took 20 s for "the" in the
    // short chat: left out.)
    let plans = [
        (
            "every match",
            "SELECT h.row_id FROM words CROSS JOIN hit h ON h.id = words.rowid \
             WHERE words MATCH ?1 AND h.agent_id IN (SELECT value FROM json_each(?2))",
        ),
        ("chat rows, matches once", MATCHES_IN_CHAT),
    ];
    for chat in ["agent-0000", "agent-long"] {
        let agents = json_list(&[chat.to_string()]);
        for words in ["the", "k", "ka", "zanzibarquest"] {
            let query = fts_query(words).unwrap();
            for (name, sql) in plans {
                let started = std::time::Instant::now();
                let mut statement = reader.db.prepare(sql).unwrap();
                let found = statement
                    .query_map(params![query, agents], |_| Ok(()))
                    .unwrap()
                    .count();
                println!(
                    "positions {words:?} in {chat}, {name}: {:.1} ms, {found} rows",
                    started.elapsed().as_secs_f64() * 1000.0
                );
            }
        }
    }
    // As the reader answers it.
    for chat in ["agent-0000", "agent-long"] {
        let one = vec![chat.to_string()];
        for words in ["the", "k", "ka", "zanzibarquest"] {
            let started = std::time::Instant::now();
            let found = reader
                .search(Asked {
                    words,
                    agents: &one,
                    limit: 20,
                    before: None,
                    whole: Whole::Positions,
                })
                .unwrap();
            println!(
                "search {words:?} in {chat} with positions: {:.1} ms, total {:?}",
                started.elapsed().as_secs_f64() * 1000.0,
                found.whole.total()
            );
        }
    }
}

#[test]
fn rows_of_one_millisecond_are_all_kept_past_a_thousand() {
    let (mut index, _scratch) = index();
    let rows: Vec<Row> = (0..1_500)
        .map(|n| row(&format!("same-{n}"), 5_000, n + 1, "brought whole"))
        .collect();
    index.apply("a1", &rows, &mark(1_500)).unwrap();
    index
        .apply(
            "a1",
            &[row("later", 6_000, 2_000, "brought later")],
            &mark(2_000),
        )
        .unwrap();
    let kept: i64 = index
        .db
        .query_row("SELECT count(*) FROM hit", [], |row| row.get(0))
        .unwrap();
    assert_eq!(kept, 1_501);
    // The newest row is still found first.
    assert_eq!(ids(&mut index, "brought", &["a1"])[0], "later");
}

#[test]
fn snippets_split_into_parts() {
    assert_eq!(
        parts("…to \u{1}Oslo\u{2} on \u{1}Friday\u{2}"),
        vec![
            ("…to ".to_string(), false),
            ("Oslo".to_string(), true),
            (" on ".to_string(), false),
            ("Friday".to_string(), true),
        ]
    );
}

#[test]
fn forget_drains_incremental_vacuum_and_reclaims_pages() {
    let (mut index, _scratch) = index();
    let av: i64 = index
        .db
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .unwrap();
    assert_eq!(av, 2, "new search.db must enable incremental auto_vacuum");

    let body = "ephemeral helper diagnostic log output repeated ".repeat(60);
    let rows: Vec<Row> = (0..220)
        .map(|n| row(&format!("h-{n}"), 10_000 + n as i64, n as u64 + 1, &body))
        .collect();
    index.apply("helper-gone", &rows, &mark(220)).unwrap();
    index
        .apply(
            "primary-kept",
            &[row("p-1", 20_000, 1, "important Oslo meeting notes")],
            &mark(1),
        )
        .unwrap();
    index
        .db
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let pages_before: i64 = index
        .db
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();
    assert!(pages_before > 120);

    index.forget("helper-gone").unwrap();
    let pages_after: i64 = index
        .db
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();
    assert!(
        pages_after < pages_before / 2,
        "forget() must drain incremental_vacuum from {pages_before} pages, got {pages_after}"
    );
    assert_eq!(ids(&mut index, "oslo", &["primary-kept"]), ["p-1"]);
}

#[test]
fn migrate_legacy_auto_vacuum_shrinks_dead_search_db_without_changing_user_version() {
    let unique = format!(
        "clarp-search-legacy-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let path = dir.join("search.db");

    // Build a legacy auto_vacuum=NONE search.db with >50% dead freelist.
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch(&format!(
            "PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL; {SCHEMA}"
        ))
        .unwrap();
        let body = "archived janitor output payload words ".repeat(60);
        let tx = db.unchecked_transaction().unwrap();
        for n in 1..=220_i64 {
            tx.execute(
                "INSERT INTO hit(id, agent_id, row_id, role, ts_ms, revision) VALUES (?1, 'janitor', ?2, 'assistant', ?3, ?4)",
                params![n * SAME_MS, format!("j-{n}"), n, n],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO words(rowid, text) VALUES (?1, ?2)",
                params![n * SAME_MS, body],
            )
            .unwrap();
        }
        tx.execute(
            "INSERT INTO hit(id, agent_id, row_id, role, ts_ms, revision) VALUES (?1, 'kept', 'k-1', 'user', 500, 1)",
            params![500 * SAME_MS],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO words(rowid, text) VALUES (?1, 'bergen ferry timetable')",
            params![500 * SAME_MS],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO agent(agent_id, revision, begins_after, older_than, complete) VALUES ('kept', 1, 0, 'k-1', 1)",
            [],
        )
        .unwrap();
        tx.commit().unwrap();
        db.execute(
            "DELETE FROM words WHERE rowid IN (SELECT id FROM hit WHERE agent_id = 'janitor')",
            [],
        )
        .unwrap();
        db.execute("DELETE FROM hit WHERE agent_id = 'janitor'", [])
            .unwrap();
        db.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }

    let (mut index, anew) = SearchIndex::open(&path).unwrap();
    assert!(!anew);
    // open() must never run VACUUM on the boot path.
    let av_on_open: i64 = index
        .db
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .unwrap();
    assert_eq!(av_on_open, 0);
    let pages_before: i64 = index
        .db
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();

    assert!(index.migrate_legacy_auto_vacuum().unwrap());
    let av_after: i64 = index
        .db
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .unwrap();
    let uv_after: i64 = index
        .db
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    let pages_after: i64 = index
        .db
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();
    assert_eq!(av_after, 2);
    assert_eq!(uv_after, 0);
    assert!(
        pages_after < pages_before / 3,
        "expected legacy search.db to shrink from {pages_before} pages, got {pages_after}"
    );
    assert_eq!(ids(&mut index, "bergen", &["kept"]), ["k-1"]);
    // Subsequent calls are no-ops.
    assert!(!index.migrate_legacy_auto_vacuum().unwrap());
}

#[test]
fn migrate_legacy_auto_vacuum_skips_healthy_search_db() {
    let unique = format!(
        "clarp-search-healthy-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).unwrap();
    let _scratch = Scratch(dir.clone());
    let path = dir.join("search.db");
    {
        let db = Connection::open(&path).unwrap();
        db.execute_batch(&format!(
            "PRAGMA auto_vacuum=NONE; PRAGMA journal_mode=WAL; {SCHEMA}"
        ))
        .unwrap();
    }
    let (mut index, anew) = SearchIndex::open(&path).unwrap();
    assert!(!anew);
    index
        .apply(
            "a1",
            &[row("r1", 1000, 1, "healthy indexed conversation")],
            &mark(1),
        )
        .unwrap();
    assert!(!index.migrate_legacy_auto_vacuum().unwrap());
    let av: i64 = index
        .db
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .unwrap();
    assert_eq!(av, 0);
}

#[test]
fn repeated_forgets_and_updates_keep_fts5_compact() {
    let (mut index, _scratch) = index();
    // Seed a realistic baseline across many distinct terms so words_data spans dozens of
    // FTS5 pages before repeated ephemeral-agent churn begins.
    let baseline: Vec<Row> = (1..=1_500_i64)
        .map(|n| {
            row(
                &format!("b-{n}"),
                10_000 + n,
                u64::try_from(n).unwrap(),
                &format!(
                    "baseline message {n} tok{} tok{} trondheim harbour oslo bergen stavanger word{n}a word{n}b ",
                    n % 503,
                    n % 701
                )
                .repeat(4),
            )
        })
        .collect();
    index.apply("kept", &baseline, &mark(1_500)).unwrap();
    index
        .db
        .execute("INSERT INTO words(words) VALUES('optimize')", [])
        .unwrap();
    index.compact().unwrap();

    let words_bytes_before: i64 = index
        .db
        .query_row(
            "SELECT coalesce(sum(length(block)), 0) FROM words_data",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let file_bytes_before = std::fs::metadata(&index.path).unwrap().len();

    // Simulate 40 ephemeral helper agents being indexed, updated with identical text (no-op),
    // and then forgotten. With positive FTS5 merge steps, words_data must not balloon.
    for cycle in 0..40_u64 {
        let helper = format!("helper-{cycle}");
        let base_ts = 50_000 + i64::try_from(cycle * 10).unwrap();
        let helper_rows: Vec<Row> = (0..4_u64)
            .map(|j| {
                row(
                    &format!("h-{cycle}-{j}"),
                    base_ts + i64::try_from(j).unwrap(),
                    j + 1,
                    &format!("ephemeral helper {cycle} step {j} uniq{cycle}_{j} ").repeat(6),
                )
            })
            .collect();
        index.apply(&helper, &helper_rows, &mark(4)).unwrap();
        // Re-applying identical text at a higher revision skips FTS5 delete/re-insert.
        let unchanged: Vec<Row> = helper_rows
            .iter()
            .map(|r| Row {
                revision: r.revision + 10,
                ..r.clone()
            })
            .collect();
        index.apply(&helper, &unchanged, &mark(14)).unwrap();
        index.forget(&helper).unwrap();
    }
    index.maintain().unwrap();

    let words_bytes_after: i64 = index
        .db
        .query_row(
            "SELECT coalesce(sum(length(block)), 0) FROM words_data",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let file_bytes_after = std::fs::metadata(&index.path).unwrap().len();
    assert!(
        words_bytes_after <= words_bytes_before + (words_bytes_before / 4) + 64 * 1024,
        "words_data ballooned after 40 forget cycles: before={words_bytes_before}B after={words_bytes_after}B"
    );
    assert!(
        file_bytes_after <= file_bytes_before + (file_bytes_before / 4) + 256 * 1024,
        "search.db ballooned after 40 forget cycles: before={file_bytes_before}B after={file_bytes_after}B"
    );
    assert_eq!(ids(&mut index, "word42a", &["kept"]), ["b-42"]);
}

#[test]
fn compact_collapses_fragmented_fts5_segments_and_reclaims_freelist() {
    let (mut index, _scratch) = index();
    let baseline: Vec<Row> = (1..=1_500_i64)
        .map(|n| {
            row(
                &format!("k-{n}"),
                10_000 + n,
                u64::try_from(n).unwrap(),
                &format!(
                    "retained conversation {n} tok{} tok{} fjord harbour word{n}z ",
                    n % 503,
                    n % 701
                )
                .repeat(4),
            )
        })
        .collect();
    index.apply("kept", &baseline, &mark(1_500)).unwrap();
    index
        .db
        .execute("INSERT INTO words(words) VALUES('optimize')", [])
        .unwrap();
    index.compact().unwrap();
    let baseline_words: i64 = index
        .db
        .query_row(
            "SELECT coalesce(sum(length(block)), 0) FROM words_data",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let baseline_pages: i64 = index
        .db
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();

    // Reproduce legacy partial-merge fragmentation by forcing small negative merges after
    // ephemeral inserts and deletes.
    for cycle in 0..35_u64 {
        let helper = format!("frag-{cycle}");
        let base_ts = 80_000 + i64::try_from(cycle * 10).unwrap();
        let rows = [row(
            &format!("f-{cycle}"),
            base_ts,
            1,
            &format!("fragmented temp {cycle} payload uniq{cycle} ").repeat(8),
        )];
        index.apply(&helper, &rows, &mark(1)).unwrap();
        index
            .db
            .execute(
                "DELETE FROM words WHERE rowid IN (SELECT id FROM hit WHERE agent_id = ?1)",
                [&helper],
            )
            .unwrap();
        index
            .db
            .execute("DELETE FROM hit WHERE agent_id = ?1", [&helper])
            .unwrap();
        index
            .db
            .execute("DELETE FROM agent WHERE agent_id = ?1", [&helper])
            .unwrap();
        index
            .db
            .execute("INSERT INTO words(words, rank) VALUES('merge', -15)", [])
            .unwrap();
    }
    let bloated_words: i64 = index
        .db
        .query_row(
            "SELECT coalesce(sum(length(block)), 0) FROM words_data",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        bloated_words > baseline_words * 2,
        "expected fragmented words_data > 2x baseline: baseline={baseline_words}B bloated={bloated_words}B"
    );

    index.compact().unwrap();

    let compacted_words: i64 = index
        .db
        .query_row(
            "SELECT coalesce(sum(length(block)), 0) FROM words_data",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let freelist_after: i64 = index
        .db
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap();
    let pages_after: i64 = index
        .db
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    let uv: i64 = index
        .db
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert!(
        compacted_words <= baseline_words + 16 * 1024,
        "compact() must collapse fragmented words_data back near baseline: baseline={baseline_words}B compacted={compacted_words}B"
    );
    assert_eq!(freelist_after, 0, "compact() must drain freelist pages");
    assert!(
        pages_after <= baseline_pages + 32,
        "compact() must shrink DB pages back near baseline: baseline={baseline_pages} after={pages_after}"
    );
    assert_eq!(uv, 0, "compact() must never alter user_version");
    assert_eq!(ids(&mut index, "word77z", &["kept"]), ["k-77"]);
}

#[test]
fn kept_text_borrows_clean_input_and_scrubs_sentinels() {
    let clean = "plain UTF-8 text with ø æ å and emoji";
    let kept = kept_text(clean);
    assert!(matches!(kept, std::borrow::Cow::Borrowed(_)));
    assert_eq!(kept.as_ref(), clean);

    let dirty = format!("before{OPEN}marked{CLOSE}after");
    let scrubbed = kept_text(&dirty);
    assert!(matches!(scrubbed, std::borrow::Cow::Owned(_)));
    assert_eq!(scrubbed.as_ref(), "before marked after");
}

#[test]
fn parts_and_json_list_preserve_utf8_and_control_escaping() {
    let snippet = format!("hei {OPEN}Oslofjorden{CLOSE} i dag og {OPEN}møte{CLOSE}");
    assert_eq!(
        parts(&snippet),
        vec![
            ("hei ".to_string(), false),
            ("Oslofjorden".to_string(), true),
            (" i dag og ".to_string(), false),
            ("møte".to_string(), true),
        ]
    );
    assert_eq!(parts(""), Vec::<(String, bool)>::new());

    let encoded = json_list(&["a1".to_string(), "b\"\\c\n".to_string()]);
    assert_eq!(encoded, r#"["a1","b\"\\c\u000a"]"#);
}

#[test]
fn forget_many_purges_multiple_agents_atomically_and_preserves_others() {
    let (mut index, _scratch) = index();
    index
        .apply(
            "keep",
            &[row("k1", 1000, 1, "beacon signal")],
            &mark(1),
        )
        .unwrap();
    for name in ["gone-1", "gone-2", "gone-3"] {
        index
            .apply(
                name,
                &[
                    row("r1", 2000, 1, "beacon ephemeral one"),
                    row("r2", 2001, 2, "beacon ephemeral two"),
                ],
                &mark(2),
            )
            .unwrap();
    }
    let removed = index.forget_many(&["gone-1", "gone-2", "gone-3"]).unwrap();
    assert_eq!(removed, 6);
    assert_eq!(index.forget_many(&[]).unwrap(), 0);
    let marks = index.marks().unwrap();
    assert!(marks.contains_key("keep"));
    assert!(!marks.contains_key("gone-1"));
    assert!(!marks.contains_key("gone-2"));
    assert!(!marks.contains_key("gone-3"));
    assert_eq!(ids(&mut index, "beacon", &["keep", "gone-1", "gone-2"]), ["k1"]);
}
