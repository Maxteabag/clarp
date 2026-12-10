use super::*;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "clarp-admin-ops-{label}-{}-{}",
        std::process::id(),
        crate::ids::hex(6)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn backup_create_and_verify_detects_corruption_and_validates_sqlite() {
    let root = temp_dir("backup");
    let data = root.join("data");
    std::fs::create_dir_all(data.join("agents/a1")).unwrap();

    for rel in ["fleet.db", "agents/a1/log.db"] {
        let conn = Connection::open(data.join(rel)).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; CREATE TABLE t (k TEXT PRIMARY KEY, v TEXT); \
             INSERT INTO t VALUES ('hello', 'world');",
        )
        .unwrap();
    }

    let dest = root.join("snap");
    let created = create_backup(&data, &dest, "srv-1", 1_700_000_000_000).unwrap();
    assert_eq!(created["ok"], true);
    assert_eq!(created["databases"], 2);

    let verified = verify_backup(&dest).unwrap();
    assert_eq!(verified["ok"], true, "{verified}");
    assert_eq!(verified["verified"], 2);

    // Refuses overwriting non-empty destination.
    let again = create_backup(&data, &dest, "srv-1", 1_700_000_000_001);
    assert!(again.is_err());

    // Corrupting a backed-up database fails verification.
    let mut bytes = std::fs::read(dest.join("fleet.db")).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(dest.join("fleet.db"), bytes).unwrap();
    let bad = verify_backup(&dest).unwrap();
    assert_eq!(bad["ok"], false, "{bad}");
    assert!(
        bad["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e.as_str().unwrap_or("").contains("sha256 mismatch")),
        "{bad}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn apns_doctor_summary_matches_documented_modes() {
    let off = apns_doctor_summary("off", false, "", false, false);
    assert_eq!(off["ok"], true);
    assert!(off["line"].as_str().unwrap().contains("push: off"));

    let direct_missing = apns_doctor_summary("direct", false, "", false, false);
    assert_eq!(direct_missing["ok"], false);

    let relay_bad = apns_doctor_summary("relay", false, "http://plain", false, false);
    assert_eq!(relay_bad["ok"], false);

    let relay_ok = apns_doctor_summary("auto", true, "https://push.example.com", true, true);
    assert_eq!(relay_ok["ok"], true);
    assert!(
        relay_ok["line"]
            .as_str()
            .unwrap()
            .contains("relay via Audio Central")
    );
    assert!(relay_ok["line"].as_str().unwrap().contains("fallback"));
}
