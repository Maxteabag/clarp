use super::*;
use std::{fs, io::Write, path::PathBuf};

struct Fixture {
    root: PathBuf,
    parent: PathBuf,
    children: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("clarp-helper-test-{}", crate::ids::hex(12)));
        let project = root.join(clarp_backend::past::claude_project("/fixture"));
        let children = project.join("parent/subagents");
        fs::create_dir_all(&children).unwrap();
        let parent = project.join("parent.jsonl");
        fs::write(&parent, b"").unwrap();
        Self {
            root,
            parent,
            children,
        }
    }
    fn poll(
        &self,
        source: &mut HelperSource,
        clock: &mut RefreshClock,
        now: Instant,
        live: bool,
    ) {
        if clock.due(live, now).is_some_and(|at| at <= now) {
            clock.started(now);
            source.scan(&self.root, "/fixture", "parent", false);
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn provider_refresh_and_final_boundary_use_the_bound_sessions_store() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let alias = f.parent.with_file_name("alias.jsonl");
    symlink(&f.parent, &alias).unwrap();
    fs::write(&f.parent, b"{}\n").unwrap();
    let mark = boundary(&f.root, "/fixture", "parent").unwrap();
    assert_eq!(boundary(&f.root, "/fixture", "alias").unwrap(), mark);
    let mut read = ProviderRead {
        helpers: false,
        parent: false,
        visit: clarp_kernel::provider_tasks::Session::default().visit("alias".into()),
    };
    let mut source = HelperSource::default();
    source
        .read_visit(&f.root, "/fixture", &mut read, 0)
        .unwrap();
    assert_eq!(
        (
            read.visit.cursor.device,
            read.visit.cursor.inode,
            read.visit.cursor.offset
        ),
        mark
    );
    // A file with that name in another project does not belong to this runtime.
    assert_eq!(boundary(&f.root, "/other", "alias").unwrap(), (0, 0, 0));
    assert!(boundary(&f.root, "/fixture", "../alias").is_err());
    // A new in-store target starts its own cursor even if the alias name is unchanged.
    let second = f.parent.with_file_name("second.jsonl");
    fs::write(&second, b"{}\n{}\n").unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(&second, &alias).unwrap();
    source
        .read_visit(&f.root, "/fixture", &mut read, 0)
        .unwrap();
    let second_mark = boundary(&f.root, "/fixture", "second").unwrap();
    assert_eq!(
        (
            read.visit.cursor.device,
            read.visit.cursor.inode,
            read.visit.cursor.offset
        ),
        second_mark
    );
    // Retargeting the alias outside the store cannot advance either cursor.
    let other = Fixture::new();
    fs::write(&other.parent, b"{}\n{}\n").unwrap();
    fs::remove_file(&alias).unwrap();
    symlink(&other.parent, &alias).unwrap();
    assert!(boundary(&f.root, "/fixture", "alias").is_err());
    let before = read.visit.cursor.clone();
    assert!(
        source
            .read_visit(&f.root, "/fixture", &mut read, 0)
            .is_err()
    );
    assert_eq!(read.visit.cursor, before);
}

#[test]
fn provider_refresh_follows_the_recorded_python_file_visits() {
    let steps: Vec<Value> = serde_json::from_str(include_str!(
        "../../clarp-kernel/tests/fixtures/provider-reader.json"
    ))
    .unwrap();
    let f = Fixture::new();
    let mut source = HelperSource::default();
    let mut read = ProviderRead {
        helpers: false,
        parent: false,
        visit: clarp_kernel::provider_tasks::Session::default().visit("parent".into()),
    };
    let mut count = 0;
    for step in steps {
        let bytes = step["data"].as_str().unwrap().as_bytes();
        match step["operation"].as_str().unwrap() {
            "replace" => {
                let fresh = f.parent.with_extension("new");
                fs::write(&fresh, bytes).unwrap();
                fs::rename(fresh, &f.parent).unwrap();
            }
            "truncate" => fs::write(&f.parent, bytes).unwrap(),
            "append" => fs::OpenOptions::new()
                .append(true)
                .open(&f.parent)
                .unwrap()
                .write_all(bytes)
                .unwrap(),
            other => panic!("unexpected fixture operation {other}"),
        }
        read.visit.actions.clear();
        source
            .read_visit(&f.root, "/fixture", &mut read, 1_800_000_000_000)
            .unwrap();
        let c = &read.visit.cursor;
        assert_eq!(
            json!([c.offset, c.action_offset, u8::from(c.discarding)]),
            step["cursor"],
            "visit {count}"
        );
        assert_eq!(
            json!(
                read.visit
                    .actions
                    .iter()
                    .map(|e| &e.tool)
                    .collect::<Vec<_>>()
            ),
            step["tools"]
        );
        count += 1;
    }
    assert_eq!(count, 11);
}

#[test]
fn provider_refresh_resumes_at_the_first_uncommitted_action_and_byte() {
    let f = Fixture::new();
    let mut source = HelperSource::default();
    let mut read = ProviderRead {
        helpers: false,
        parent: false,
        visit: clarp_kernel::provider_tasks::Session::default().visit("parent".into()),
    };
    let record = |range: std::ops::Range<usize>| {
        let blocks: Vec<_> = range
            .map(|i| {
                json!({"type":"tool_use","name":"Bash","id":format!("tool-{i}"),
            "input":{"run_in_background":true}})
            })
            .collect();
        json!({"type":"assistant","timestamp":"2027-01-15T08:00:00Z","message":{"content":blocks}}).to_string()
    };
    let now = 1_800_000_000_000;
    // The newline counts toward the record ceiling. An exact record
    // survives; one byte over is skipped even across a reader restart.
    let mut exact = record(0..1);
    exact.push_str(&" ".repeat(RECORD_LIMIT - exact.len() - 1));
    exact.push('\n');
    let mut over_by_one = record(900..901);
    over_by_one.push_str(&" ".repeat(RECORD_LIMIT - over_by_one.len()));
    over_by_one.push('\n');
    let mut oversized = record(1000..1001);
    oversized.push_str(&" ".repeat(RECORD_LIMIT - oversized.len() + 1));
    std::fs::write(&f.parent, format!("{exact}{over_by_one}{oversized}")).unwrap();
    let mut seen = Vec::new();
    for _ in 0..(3 * RECORD_LIMIT / (VISIT_BYTES as usize) + 1) {
        let before = source.io_counts[1];
        source
            .read_visit(&f.root, "/fixture", &mut read, now)
            .unwrap();
        assert!(source.io_counts[1] - before <= VISIT_BYTES as usize);
        seen.extend(read.visit.actions.drain(..).map(|a| a.tool));
    }
    assert_eq!(seen, ["tool-0"]);
    assert!(read.visit.cursor.discarding);
    let mut file = fs::OpenOptions::new().append(true).open(&f.parent).unwrap();
    // This suffix could be decoded as a fresh record if the persisted
    // discard flag were lost on restart.
    writeln!(file, "{}", record(777..778)).unwrap();
    let start = file.metadata().unwrap().len();
    let many = record(1..131);
    writeln!(file, "{many}").unwrap();
    source = HelperSource::default();
    source
        .read_visit(&f.root, "/fixture", &mut read, now)
        .unwrap();
    assert_eq!(read.visit.actions.len(), 64);
    assert_eq!(read.visit.cursor.offset, start);
    assert_eq!(read.visit.cursor.action_offset, 64);
    seen.extend(read.visit.actions.drain(..).map(|a| a.tool));
    // Reopen at the saved action offset. The last two actions are
    // already in memory for the following visit and cost no file read.
    source = HelperSource::default();
    source
        .read_visit(&f.root, "/fixture", &mut read, now)
        .unwrap();
    assert_eq!(read.visit.actions.len(), 64);
    assert_eq!(read.visit.cursor.action_offset, 128);
    seen.extend(read.visit.actions.drain(..).map(|a| a.tool));
    let bytes = source.io_counts[1];
    source
        .read_visit(&f.root, "/fixture", &mut read, now)
        .unwrap();
    seen.extend(read.visit.actions.drain(..).map(|a| a.tool));
    assert_eq!(
        seen,
        (0..131).map(|i| format!("tool-{i}")).collect::<Vec<_>>()
    );
    assert!(read.visit.eof);
    assert_eq!(read.visit.cursor.offset, file.metadata().unwrap().len());
    let stats = source.io_counts[0];
    source
        .read_visit(&f.root, "/fixture", &mut read, now)
        .unwrap();
    assert_eq!(source.io_counts, [stats + 1, bytes]);
    assert!(read.visit.actions.is_empty());
    // The final record remains incomplete across a visit. Only the
    // appended newline is read to finish it by the same reader.
    let partial = record(131..132);
    write!(file, "{partial}").unwrap();
    source
        .read_visit(&f.root, "/fixture", &mut read, now)
        .unwrap();
    assert!(read.visit.actions.is_empty());
    let bytes = source.io_counts[1];
    writeln!(file).unwrap();
    source
        .read_visit(&f.root, "/fixture", &mut read, now)
        .unwrap();
    assert_eq!(read.visit.actions[0].tool, "tool-131");
    assert_eq!(source.io_counts[1] - bytes, 1);
}

#[test]
fn helper_refresh_idle_reads_nothing_and_end_reads_once() {
    let f = Fixture::new();
    let mut source = HelperSource::default();
    let mut clock = RefreshClock::default();
    let start = Instant::now();
    for s in [0, 1, 60] {
        f.poll(
            &mut source,
            &mut clock,
            start + Duration::from_secs(s),
            false,
        );
    }
    assert_eq!(source.counts, [0, 0, 0]);
    f.poll(
        &mut source,
        &mut clock,
        start + Duration::from_secs(61),
        true,
    );
    f.poll(
        &mut source,
        &mut clock,
        start + Duration::from_secs(62),
        false,
    );
    assert_eq!(source.counts, [2, 0, 0]);
    f.poll(
        &mut source,
        &mut clock,
        start + Duration::from_secs(120),
        false,
    );
    assert_eq!(source.counts, [2, 0, 0]);
}

#[test]
fn helper_refresh_live_reads_only_changed_sidecars() {
    let f = Fixture::new();
    let mut source = HelperSource::default();
    let mut clock = RefreshClock::default();
    let start = Instant::now();
    let large = json!({"message":"a".repeat(3*1024*1024)});
    fs::write(&f.parent, large.to_string()).unwrap();
    for tick in 0..2 {
        f.poll(
            &mut source,
            &mut clock,
            start + Duration::from_secs(tick),
            true,
        );
    }
    assert_eq!(source.counts, [2, 0, 0]);
    assert_eq!(source.io_counts, [2, 0]);
    let child = f.children.join("agent-fixture.jsonl");
    fs::write(&child, "synthetic").unwrap();
    let meta = f.children.join("agent-fixture.meta.json");
    fs::write(&meta, r#"{"toolUseId":"call"}"#).unwrap();
    f.poll(
        &mut source,
        &mut clock,
        start + Duration::from_secs(2),
        true,
    );
    assert_eq!(source.counts, [3, 1, 0]);
    assert_eq!(source.children["call"], child.display().to_string());
    f.poll(
        &mut source,
        &mut clock,
        start + Duration::from_secs(3),
        true,
    );
    assert_eq!(source.counts, [4, 1, 0]);
    let replacement = f.children.join("replacement");
    fs::write(&replacement, r#"{"toolUseId":"next"}"#).unwrap();
    fs::rename(&replacement, &meta).unwrap();
    f.poll(
        &mut source,
        &mut clock,
        start + Duration::from_secs(4),
        true,
    );
    assert_eq!(source.counts, [5, 2, 0]);
    assert!(!source.children.contains_key("call"));
    assert!(source.children.contains_key("next"));
    fs::write(
        &meta,
        format!(
            "{}{}",
            r#"{"toolUseId":"too-big"}"#,
            " ".repeat(META_BYTES as usize)
        ),
    )
    .unwrap();
    f.poll(
        &mut source,
        &mut clock,
        start + Duration::from_secs(5),
        true,
    );
    assert_eq!(source.counts, [6, 2, 0]);
    assert!(!source.children.contains_key("too-big"));
}

#[test]
fn helper_refresh_import_reads_only_appended_bytes() {
    let f = Fixture::new();
    let call = json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Agent","id":"alpha","input":{"description":"inspect"}}]}});
    let result = json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"alpha","content":"found"}]}});
    let text = format!(
        "{}\n{call}\n",
        json!({"type":"other","data":"x".repeat(3*1024*1024)})
    );
    fs::write(&f.parent, &text).unwrap();
    let mut source = HelperSource::default();
    source.seed(&File::open(&f.parent).unwrap(), &text).unwrap();
    let data = format!("{result}\n");
    let mid = data.len() / 2;
    let mut file = fs::OpenOptions::new().append(true).open(&f.parent).unwrap();
    file.write_all(&data.as_bytes()[..mid]).unwrap();
    source.scan(&f.root, "/fixture", "parent", true);
    assert_eq!(source.counts, [1, 0, mid]);
    assert_eq!(source.parent.cells["alpha"]["status"], "running");
    file.write_all(&data.as_bytes()[mid..]).unwrap();
    source.scan(&f.root, "/fixture", "parent", true);
    assert_eq!(source.counts, [2, 0, data.len()]);
    assert_eq!(source.parent.cells["alpha"]["status"], "ok");
    source.scan(&f.root, "/fixture", "parent", true);
    assert_eq!(source.counts, [3, 0, data.len()]);
    let replacement = f.parent.with_extension("new");
    let short = format!("{call}\n");
    fs::write(&replacement, &short).unwrap();
    fs::rename(replacement, &f.parent).unwrap();
    source.scan(&f.root, "/fixture", "parent", true);
    assert_eq!(source.counts[2], data.len() + short.len());
    assert_eq!(source.parent.cells["alpha"]["status"], "running");
    fs::write(&f.parent, b"{}\n").unwrap();
    source.scan(&f.root, "/fixture", "parent", true);
    assert_eq!(source.counts[2], data.len() + short.len() + 3);
    assert!(source.parent.cells.is_empty());
}
