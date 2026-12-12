//! A bootstrap token supplied by a deployment must never be echoed back.
use org_core::{get_meta_conn, random_token_hex, sha256_hex, Db};
use std::process::Command;

#[test]
fn configured_bootstrap_is_accepted_without_echoing_it() {
    for flag in [true, false] {
        let root = std::env::temp_dir().join(format!("org-init-{}", random_token_hex(12)));
        std::fs::create_dir(&root).unwrap();
        let value = random_token_hex(32);
        let mut app = Command::new(env!("CARGO_BIN_EXE_pod-org-host"));
        // Fail binding after setup so this test never starts a service.
        app.env_clear()
            .arg("serve")
            .arg("--data")
            .arg(&root)
            .args(["--listen", "127.0.0.1:invalid"]);
        if flag {
            app.args(["--bootstrap-token", &value]);
        } else {
            app.env("POD_ORG_BOOTSTRAP_TOKEN", &value);
        }
        let out = app.output().unwrap();
        let hash = Db::open(&root.join("org.db"))
            .unwrap()
            .with_conn(|conn| get_meta_conn(conn, "bootstrap_token_hash"))
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("failed to bind"));
        assert!(hash.as_deref() == Some(sha256_hex(value.as_bytes()).as_str()));
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains(&value),
            "credential in stdout"
        );
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains(&value),
            "credential in stderr"
        );
    }
}
