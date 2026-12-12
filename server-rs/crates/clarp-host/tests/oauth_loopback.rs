//! The real Host and connector CLI against a disposable authorization server.
#[test]
fn oauth_loopback() -> std::io::Result<()> {
    let status = std::process::Command::new("python3")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .args([
            "-B",
            "../../../tests/oauth_loopback.py",
            env!("CARGO_BIN_EXE_clarp-host"),
        ])
        .status()?;
    assert!(status.success());
    Ok(())
}
