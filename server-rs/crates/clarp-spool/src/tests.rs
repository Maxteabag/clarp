use super::*;

#[test]
fn a_folder_is_gone_when_it_is_not_there_or_is_no_folder_and_only_then() {
    let root = std::env::temp_dir().join(format!("clarp-spool-folder-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    assert_eq!(folder_gone(&root), None);
    let absent = root.join("absent");
    assert_eq!(
        folder_gone(&absent),
        Some(format!("folder_missing: {}", absent.display()))
    );
    let file = root.join("file");
    std::fs::write(&file, "").unwrap();
    assert_eq!(
        folder_gone(&file),
        Some(format!("folder_missing: not a folder: {}", file.display()))
    );
    // A path through a file is no folder either.
    let through = file.join("inside");
    assert_eq!(
        folder_gone(&through),
        Some(format!("folder_missing: {}", through.display()))
    );
    std::fs::remove_dir_all(&root).unwrap();
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("clarp-spool-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join("spool").join("turn-1.jsonl")
}

fn out(t: i64, text: &str) -> Record {
    Record {
        t,
        entry: Entry::Out(text.to_string()),
    }
}

#[test]
fn what_is_appended_is_read_back_in_order_and_the_offset_resumes() {
    let path = scratch("order");
    let reader = SpoolReader::new(&path);
    assert_eq!(
        reader.read_from(0).unwrap(),
        Read1::default(),
        "a spool that is not there yet is empty"
    );

    let mut writer = SpoolWriter::open(&path).unwrap();
    let spawned = Record {
        t: 1,
        entry: Entry::Shim(ShimEvent::Spawned { pid: 42 }),
    };
    writer.append(&spawned).unwrap();
    writer
        .append(&out(2, r#"{"type":"system","subtype":"init"}"#))
        .unwrap();
    let first = reader.read_from(0).unwrap();
    assert_eq!(
        first.records,
        vec![spawned, out(2, r#"{"type":"system","subtype":"init"}"#)]
    );

    let hook = Record {
        t: 3,
        entry: Entry::Hook {
            name: "PreToolUse".to_string(),
            data: serde_json::json!({"tool_name": "Bash"}),
        },
    };
    let gone = Record {
        t: 4,
        entry: Entry::Shim(ShimEvent::Exited {
            code: Some(0),
            signal: None,
        }),
    };
    writer.append(&hook).unwrap();
    writer
        .append(&Record {
            t: 3,
            entry: Entry::Err("a warning".to_string()),
        })
        .unwrap();
    writer.append(&gone).unwrap();
    writer.sync().unwrap();
    let second = reader.read_from(first.next_offset).unwrap();
    assert_eq!(second.records.len(), 3, "only what came after the offset");
    assert_eq!(second.records[0], hook);
    assert!(second.records[2].is_final() && !second.records[1].is_final());
    assert_eq!(
        reader.read_from(second.next_offset).unwrap().records,
        vec![],
        "and nothing twice"
    );
    assert_eq!(second.next_offset, std::fs::metadata(&path).unwrap().len());
}

#[test]
fn a_marker_only_commits_at_the_exact_spool_fence() {
    let path = scratch("fence");
    let mut writer = SpoolWriter::create(&path).unwrap();
    writer.append(&out(1, "before the fence")).unwrap();
    let fence = std::fs::metadata(&path).unwrap().len();

    writer.append(&out(2, "late output")).unwrap();
    let marker = out(3, "decision");
    assert!(!writer.append_at_and_sync(fence, &marker).unwrap());
    assert_eq!(
        SpoolReader::new(&path).read_from(fence).unwrap().records,
        [out(2, "late output")]
    );

    let new_fence = std::fs::metadata(&path).unwrap().len();
    assert!(writer.append_at_and_sync(new_fence, &marker).unwrap());
    assert_eq!(
        SpoolReader::new(&path)
            .read_from(new_fence)
            .unwrap()
            .records,
        [marker]
    );
}

#[test]
fn the_wire_form_is_one_line_with_t_s_and_d() {
    let line = serde_json::to_string(&out(7, "hello")).unwrap();
    assert_eq!(line, r#"{"t":7,"s":"out","d":"hello"}"#);
    let shim = serde_json::to_string(&Record {
        t: 8,
        entry: Entry::Shim(ShimEvent::Exited {
            code: None,
            signal: Some(9),
        }),
    })
    .unwrap();
    assert_eq!(
        shim,
        r#"{"t":8,"s":"shim","d":{"event":"exited","code":null,"signal":9}}"#
    );
}

#[test]
fn a_torn_last_line_is_not_read_until_it_is_whole() {
    let path = scratch("torn");
    let mut writer = SpoolWriter::open(&path).unwrap();
    writer.append(&out(1, "whole")).unwrap();
    // Half a record, as a crash or a reader arriving mid-write would see it.
    let mut raw = OpenOptions::new().append(true).open(&path).unwrap();
    raw.write_all(br#"{"t":2,"s":"out","d":"ha"#).unwrap();
    let reader = SpoolReader::new(&path);
    let found = reader.read_from(0).unwrap();
    assert_eq!(found.records, vec![out(1, "whole")]);
    // The rest of the line arrives; the same offset now yields it.
    raw.write_all(b"lf\"}\n").unwrap();
    assert_eq!(
        reader.read_from(found.next_offset).unwrap().records,
        vec![out(2, "half")]
    );
}

#[test]
fn a_damaged_line_is_reported_and_passed() {
    let path = scratch("damaged");
    let mut writer = SpoolWriter::open(&path).unwrap();
    writer.append(&out(1, "before")).unwrap();
    OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"this is not a record\n")
        .unwrap();
    writer.append(&out(3, "after")).unwrap();
    let found = SpoolReader::new(&path).read_from(0).unwrap();
    assert_eq!(found.records, vec![out(1, "before"), out(3, "after")]);
    assert_eq!(found.damaged.len(), 1);
    assert_eq!(
        found.damaged[0].offset,
        serde_json::to_string(&out(1, "before")).unwrap().len() as u64 + 1
    );
}

#[test]
fn a_spool_is_read_in_windows_that_join_up() {
    let path = scratch("windows");
    let mut writer = SpoolWriter::open(&path).unwrap();
    for n in 0..10 {
        writer.append(&out(n, &format!("line {n}"))).unwrap();
    }
    let reader = SpoolReader::new(&path);
    let whole = reader.read_from(0).unwrap();
    let mut joined = Vec::new();
    let mut offset = 0;
    loop {
        let window = reader.read_window(offset, u64::MAX, 3).unwrap();
        if window.records.is_empty() {
            break;
        }
        assert!(
            window.records.len() <= 3,
            "a window is no longer than asked"
        );
        offset = window.next_offset;
        joined.extend(window.records);
    }
    assert_eq!(joined, whole.records, "the windows are the spool, once");
    // Up to a known position and no further: how a restart rebuilds what it had read.
    let third = reader.read_window(0, u64::MAX, 3).unwrap().next_offset;
    let upto = reader.read_window(0, third, usize::MAX).unwrap();
    assert_eq!(upto.records, whole.records[..3].to_vec());
    assert_eq!(upto.next_offset, third);
    assert!(
        reader
            .read_window(third, third, 10)
            .unwrap()
            .records
            .is_empty()
    );
}

#[test]
fn the_spool_of_a_turn_is_made_once() {
    let path = scratch("once");
    assert!(!SpoolReader::new(&path).exists());
    let mut first = SpoolWriter::create(&path).unwrap();
    first.append(&out(1, "mine")).unwrap();
    let second = SpoolWriter::create(&path);
    assert_eq!(
        second.err().map(|error| error.kind()),
        Some(io::ErrorKind::AlreadyExists),
        "a second shim for the same turn is refused"
    );
    assert!(SpoolReader::new(&path).exists());
}

#[test]
fn record_deserializes_out_of_order_fields_and_ignores_unknown_fields() {
    let out_rec: Record =
        serde_json::from_str(r#"{"d":"hello","extra":123,"s":"out","t":7}"#).unwrap();
    assert_eq!(out_rec, out(7, "hello"));

    let hook_rec: Record = serde_json::from_str(
        r#"{"d":{"name":"PostToolUse","data":{"ok":true}},"s":"hook","t":9}"#,
    )
    .unwrap();
    assert_eq!(
        hook_rec,
        Record {
            t: 9,
            entry: Entry::Hook {
                name: "PostToolUse".to_string(),
                data: serde_json::json!({"ok": true}),
            },
        }
    );

    let shim_rec: Record =
        serde_json::from_str(r#"{"d":{"event":"spawned","pid":99},"t":11,"s":"shim"}"#)
            .unwrap();
    assert_eq!(
        shim_rec,
        Record {
            t: 11,
            entry: Entry::Shim(ShimEvent::Spawned { pid: 99 }),
        }
    );

    assert!(serde_json::from_str::<Record>(r#"{"s":"out","d":"no-t"}"#).is_err());
    assert!(serde_json::from_str::<Record>(r#"{"t":1,"d":"no-s"}"#).is_err());
    assert!(serde_json::from_str::<Record>(r#"{"t":1,"s":"out"}"#).is_err());
}
