use std::path::Path;
use std::sync::{Arc, Mutex};

use clarp_ports::clock::ManualClock;

/// The calls that write what the Host keeps. A `let _ =` that throws one's result away
/// says nothing when the write fails.
const WRITES: [&str; 14] = [
    "keep",
    "keep_register",
    "remove",
    "open",
    "set",
    "delete",
    "put",
    "put_together",
    "save",
    "noted",
    "amend_any",
    "finish",
    "greeting_admitted",
    "change_together",
];

/// The writes a text throws away with `let _ =`, each by its line and what it called up
/// to its first parenthesis: `app.fleet.keep`. A write is a method of what keeps, or the
/// Oracle's `keep`; a function of another name of its own (`put` of a socket) is none,
/// and so is an answer to whoever asked (`answer.send`).
fn thrown_away(text: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for (at, _) in text.match_indices("let _ =") {
        let line = text[..at].lines().count();
        let rest = &text[at + "let _ =".len()..];
        let called: String = rest
            .split('(')
            .next()
            .unwrap_or("")
            .chars()
            .filter(|sign| !sign.is_whitespace())
            .collect();
        let last = called.rsplit(['.', ':']).next().unwrap_or("");
        let method = called.contains('.') || called.contains("::");
        if (method && WRITES.contains(&last)) || called == "keep" {
            found.push((line, called));
        }
    }
    found
}

fn sources(dir: &Path, into: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, into);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            into.push(path);
        }
    }
}

#[test]
fn no_write_of_the_host_has_its_failure_thrown_away() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    sources(&root, &mut files);
    assert!(files.len() > 50, "{}", root.display());
    // This file names what it looks for.
    files.retain(|file| {
            !file.ends_with("unkept.rs")
                && !file.ends_with("unkept_tests.rs")
                && !file.ends_with("unkept_port_tests.rs")
        });
    let mut thrown = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for (line, called) in thrown_away(&text) {
            thrown.push(format!("{}:{line} {called}", file.display()));
        }
    }
    assert!(thrown.is_empty(), "{thrown:#?}");
}

#[test]
fn a_write_thrown_away_is_found_and_nothing_else() {
    let text = [
        "x",
        "        let _ = app",
        "            .fleet",
        "            .keep(KIND, k, None)",
        "            .await;",
        "        let _ = answer.send(Ok(self.keep(kind, &key, value)));",
        "        let _ = std::fs::remove_dir_all(&dir);",
        "        let _ = self.store.delete(CODES, &digest);",
        "        let _ = keep(app, CONTACT_KEY, String::new()).await;",
        "        let _ = Self::keep_register(app, &held.register).await;",
        "        let _ = put(&mut sink, Message::Close(None)).await;",
        "        let _ = app.fleet.amend_any(agent_id, amend).await?;",
        "        let _ = member.agent.stop(FROM_A_JANITOR.to_string()).await;",
    ]
    .join("\n");
    assert_eq!(
        thrown_away(&text),
        [
            (2, "app.fleet.keep".to_string()),
            (8, "self.store.delete".to_string()),
            (9, "keep".to_string()),
            (10, "Self::keep_register".to_string()),
            (12, "app.fleet.amend_any".to_string()),
        ]
    );
    let line = Arc::new(Mutex::new(Vec::new()));
    let said = line.clone();
    let clock = Arc::new(clarp_ports::clock::SystemClock);
    let log = super::Log::to(
        move |text| said.lock().unwrap().push(text.to_string()),
        clock,
    );
    log.unkept("used", "disk full");
    assert_eq!(
        *line.lock().unwrap(),
        ["clarp-host: a record of the kind used was not kept: disk full"]
    );
}

#[test]
fn reads_and_writes_coalesce_independently() {
    let clock = Arc::new(ManualClock::starting_at(1000));
    let lines = Arc::new(Mutex::new(Vec::new()));
    let said = lines.clone();
    let log = super::Log::to(
        move |text| said.lock().unwrap().push(text.to_owned()),
        clock.clone(),
    );
    log.unread("ring", "busy");
    log.unkept("ring", "busy");
    clock.advance_ms(59_999);
    log.unread("ring", "busy");
    clock.advance_ms(1);
    log.unread("ring", "busy");
    assert_eq!(
        *lines.lock().unwrap(),
        [
            "clarp-host: the records of the kind ring could not be read: busy",
            "clarp-host: a record of the kind ring was not kept: busy",
            "clarp-host: the records of the kind ring could not be read: busy (2 times since it was last said)",
        ]
    );
}

#[test]
fn a_failure_that_goes_on_is_said_again_a_minute_after_with_how_often() {
    let clock = Arc::new(ManualClock::starting_at(1_795_000_000_000));
    let lines = Arc::new(Mutex::new(Vec::<String>::new()));
    let said = lines.clone();
    let log = super::Log::to(
        move |text| said.lock().unwrap().push(text.to_string()),
        clock.clone(),
    );
    let line = |kind: &str, why: &str| {
        format!("clarp-host: a record of the kind {kind} was not kept: {why}")
    };
    // The first at once; forty more within the minute are held back.
    log.unkept("used", "disk full");
    for _ in 0..40 {
        clock.advance_ms(1_000);
        log.unkept("used", "disk full");
    }
    // Another kind, and other words, are other failures: said at once.
    log.unkept("chip", "disk full");
    log.unkept("used", "database is locked");
    // A minute after it was said: again, with how often since, this one counted.
    clock.advance_ms(20_000);
    log.unkept("used", "disk full");
    // A minute later, once: nothing was held back.
    clock.advance_ms(60_000);
    log.unkept("used", "disk full");
    // Held back again, within its minute.
    clock.advance_ms(59_999);
    log.unkept("used", "disk full");
    let full = line("used", "disk full");
    assert_eq!(
        *lines.lock().unwrap(),
        [
            full.clone(),
            line("chip", "disk full"),
            line("used", "database is locked"),
            format!("{full} (41 times since it was last said)"),
            full.clone(),
        ]
    );
    // Not seen for ten minutes, it is new again: said at once, alone.
    clock.advance_ms(10 * super::AGAIN_AFTER_MS);
    log.unkept("used", "disk full");
    assert_eq!(lines.lock().unwrap().len(), 6);
    assert_eq!(lines.lock().unwrap()[5], full);
}
