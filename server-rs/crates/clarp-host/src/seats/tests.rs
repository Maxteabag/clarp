use serde_json::json;

use super::*;

/// A program in the place of the owner's tool.
fn tool(dir: &std::path::Path, name: &str, body: &str, renews: bool) -> Desk {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    Desk::new(path.to_str().unwrap(), renews)
}

#[tokio::test]
async fn a_tool_whose_file_is_still_open_for_writing_is_started_once_it_is_free() {
    let dir = std::env::temp_dir().join(format!("clarp-seats-busy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let busy = tool(&dir, "busy", "printf '{}'", false);
    // Held open for writing, as by a process forked while the file was written: it cannot
    // be started until that lets go of it.
    let held = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("busy"))
        .unwrap();
    let lets_go = std::thread::spawn(move || {
        std::thread::sleep(BUSY_APART * 3);
        drop(held);
    });
    assert_eq!(busy.asking((&["tui"], 20)).await, Ok(json!({})));
    lets_go.join().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn an_asking_of_the_tool_is_read_to_its_end_or_ended_at_its_time() {
    let dir = std::env::temp_dir().join(format!("clarp-seats-tool-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // What it prints is read; it is given what it is asked, and told to renew no login
    // unless this Host keeps the logins.
    let says =
        r#"printf '{"asked": "%s %s", "renew": "%s"}' "$1" "$2" "${HOTSEAT_NO_REFRESH:-yes}""#;
    let reads = tool(&dir, "reads", says, false);
    let said = reads.asking((&["tui", "--snapshot"], 20)).await;
    assert_eq!(said, Ok(json!({ "asked": "tui --snapshot", "renew": "1" })));
    let keeps = tool(&dir, "keeps", says, true);
    let said = keeps.asking((&["list", "--json"], 20)).await;
    assert_eq!(said, Ok(json!({ "asked": "list --json", "renew": "yes" })));
    // One that ends badly, one that prints what cannot be read, one that is not there, and
    // a Host that was told none.
    let bad = tool(&dir, "bad", "printf '{}'\nexit 3", false);
    assert_eq!(bad.asking((&["tui"], 20)).await, Err(Failed::DidNotRun));
    let odd = tool(&dir, "odd", "echo Reading account quotas", false);
    assert_eq!(odd.asking((&["tui"], 20)).await, Err(Failed::NotReadable));
    let absent = Desk::new(dir.join("absent").to_str().unwrap(), false);
    assert_eq!(absent.asking((&["tui"], 20)).await, Err(Failed::DidNotRun));
    assert!(absent.told());
    let untold = Desk::new("", false);
    assert_eq!(untold.asking((&["tui"], 20)).await, Err(Failed::DidNotRun));
    assert!(!untold.told());
    // No more than the most is read of what it prints: what is cut off there is no answer.
    let prints = |bytes: u32| {
        format!(r#"printf '{{"a": "'; head -c {bytes} /dev/zero | tr '\0' a; printf '"}}'"#)
    };
    let much = tool(&dir, "much", &prints(9_000_000), false);
    assert!(much.asking((&["tui"], 20)).await.is_err());
    let enough = tool(&dir, "enough", &prints(7_000_000), false);
    assert!(enough.asking((&["tui"], 20)).await.is_ok());
    // One that takes too long is ended, with what it started: what that would have left
    // behind a little later is not there.
    let left = dir.join("left-behind");
    let lingers = format!(
        "(sleep 2; echo late > {}) &\nwait\nprintf '{{}}'",
        left.display()
    );
    let slow = tool(&dir, "slow", &lingers, false);
    let began = std::time::Instant::now();
    assert_eq!(slow.asking((&["tui"], 1)).await, Err(Failed::TookTooLong));
    assert!(
        began.elapsed() < Duration::from_millis(1_900),
        "it was waited for to its end"
    );
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(!left.exists(), "what it started went on");
    std::fs::remove_dir_all(&dir).unwrap();
}
