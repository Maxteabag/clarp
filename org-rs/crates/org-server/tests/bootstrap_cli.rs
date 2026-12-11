//! Exercise startup up to bind, without starting a service or printing credentials.
use std::process::Command;

fn startup(args: &[&str]) -> String {
    let dir = std::env::temp_dir().join(format!("pod-org-test-{}", uuid::Uuid::new_v4()));
    let output = Command::new(env!("CARGO_BIN_EXE_pod-org-host"))
        .args(["serve", "--listen", "invalid"])
        .arg("--data")
        .arg(&dir)
        .args(args)
        .output()
        .unwrap();
    if dir.exists() {
        std::fs::remove_dir_all(dir).unwrap();
    }
    assert!(!output.status.success());
    String::from_utf8([output.stdout, output.stderr].concat()).unwrap()
}

#[test]
fn supplied_secret_stays_out_of_logs() {
    let marker = uuid::Uuid::new_v4().to_string();
    let output = startup(&["--bootstrap-token", &marker]);
    assert!(output.contains("failed to bind"));
    assert!(!output.contains(&marker));
    assert!(!output.contains("BOOTSTRAP_TOKEN="));
}

#[test]
fn missing_value_does_not_generate_an_unexpected_token() {
    let output = startup(&["--bootstrap-token"]);
    assert!(!output.contains("BOOTSTRAP_TOKEN="));
    assert!(!output.contains("failed to bind"));
}

#[test]
fn interactive_setup_can_still_read_the_generated_token() {
    assert!(startup(&[]).contains("BOOTSTRAP_TOKEN=pod_boot_"));
}

#[test]
fn token_file_is_required_readable_and_single_line() {
    let file = std::env::temp_dir().join(format!("pod-org-input-{}", uuid::Uuid::new_v4()));
    let args = ["--bootstrap-token-file", file.to_str().unwrap()];
    assert!(startup(&args).contains("cannot read bootstrap token file"));
    for bad in ["", "   ", "first\nsecond"] {
        std::fs::write(&file, bad).unwrap();
        assert!(startup(&args).contains("single non-empty"));
    }
    let marker = uuid::Uuid::new_v4().to_string();
    std::fs::write(&file, format!("{marker}\n")).unwrap();
    let output = startup(&args);
    std::fs::remove_file(file).unwrap();
    assert!(output.contains("failed to bind"));
    assert!(!output.contains(&marker));
    assert!(!output.contains("BOOTSTRAP_TOKEN="));
}
