//! Start the packaged CLI against a disposable data directory on loopback.
use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

struct Server {
    child: Child,
    root: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        std::fs::remove_dir_all(&self.root).unwrap();
    }
}

#[tokio::test]
async fn a_dynamic_listener_reports_its_actual_port() {
    let root = std::env::temp_dir().join(format!("pod-org-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let token = root.join("bootstrap");
    let supplied = uuid::Uuid::new_v4().to_string();
    std::fs::write(&token, &supplied).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_pod-org-host"))
        .arg("serve")
        .arg("--data")
        .arg(root.join("data"))
        .args(["--listen", "127.0.0.1:0", "--bootstrap-token-file"])
        .arg(token)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut server = Server { child, root };
    let mut output = BufReader::new(server.child.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert!(!line.contains(&supplied));
    let address: SocketAddr = line
        .strip_prefix("pod-org-host listening on ")
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(address.ip().is_loopback());
    assert_ne!(address.port(), 0);
    let health: serde_json::Value = reqwest::get(format!("http://{address}/healthz"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["ok"], true);
}
