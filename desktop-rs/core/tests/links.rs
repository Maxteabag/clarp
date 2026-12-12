use clarp_core::links::{agent_terminal_command, local_report_path, terminal_command};

#[test]
fn the_terminal_runs_this_desktop_as_the_bridge_to_the_hosts_terminal() {
    let command = agent_terminal_command("/opt/clarp/clarp-slint", "rachel", "https://host.example");
    assert_eq!(command, ["/opt/clarp/clarp-slint", "--agent-terminal", "rachel", "--host", "https://host.example"]);
    if cfg!(windows) {
        assert_eq!(terminal_command(false, "t", "w", &command), (command[0].clone(), command[1..].to_vec()));
        return;
    }
    let (launcher, arguments) = terminal_command(true, "Rachel — claude", "/work/project with spaces", &command);
    assert_eq!(launcher, "xdg-terminal-exec");
    assert_eq!(
        arguments,
        ["--dir=/work/project with spaces", "--title=Rachel — claude", "--", "/opt/clarp/clarp-slint", "--agent-terminal", "rachel", "--host", "https://host.example"]
    );
    let (fallback, arguments) = terminal_command(false, "t", "/w", &command);
    assert_eq!((fallback.as_str(), &arguments[..2]), ("x-terminal-emulator", &["-e".to_owned(), "/opt/clarp/clarp-slint".to_owned()][..]));
}

#[test]
#[cfg(unix)]
fn only_readable_non_executable_reports_open() {
    use std::os::unix::fs::PermissionsExt;
    let directory = std::env::temp_dir().join(format!("clarp-reports-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let write = |name: &str, bytes: &[u8], mode: u32| {
        let path = directory.join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path.to_string_lossy().into_owned()
    };
    let report = write("report.html", b"<html><body>ok</body></html>", 0o600);
    assert!(local_report_path(&report).is_some());
    assert!(local_report_path(&format!("file://{report}")).is_some());
    assert!(local_report_path(&format!("file://{report}?x=1")).is_none(), "no query");
    assert!(local_report_path(&format!("file://elsewhere{report}")).is_none(), "no remote host");
    assert!(local_report_path(&write("run.html", b"<html>", 0o700)).is_none(), "executable");
    assert!(local_report_path(&write("script.txt", b"#!/bin/sh\nrm -rf ~", 0o600)).is_none(), "a script by content");
    assert!(local_report_path(&write("app.txt", b"[Desktop Entry]\nExec=x", 0o600)).is_none(), "a desktop entry");
    assert!(local_report_path(&write("tool.sh", b"echo hi", 0o600)).is_none(), "unlisted extension");
    assert!(local_report_path(&write("fake.png", b"not a png", 0o600)).is_none(), "content must match");
    assert!(local_report_path(&write("real.png", b"\x89PNG\r\n\x1a\nrest", 0o600)).is_some());
    assert!(local_report_path(&write("locked.txt", b"secret", 0o000)).is_none(), "no read bits");
    assert!(local_report_path("/definitely/not/there.html").is_none());
    assert!(local_report_path(&write("write-only.txt", b"text", 0o200)).is_none(), "write-only");
    // A link opens its target, by the target's canonical path.
    let alias = directory.join("alias.html");
    std::os::unix::fs::symlink(&report, &alias).unwrap();
    let canonical = std::fs::canonicalize(&report).unwrap();
    assert_eq!(local_report_path(&format!("file://{}", alias.display())), Some(canonical.clone()));
    assert!(local_report_path(&directory.to_string_lossy()).is_none(), "a directory");
    std::fs::remove_dir_all(directory).ok();
}

#[cfg(windows)]
#[test]
fn only_local_drive_reports_open() {
    use clarp_core::links::is_safe_opener_target;
    for name in ["CON.txt", "com1.png", "LPT².md", "NUL"] {
        assert_eq!(clarp_core::links::safe_cache_filename(name, "file"), format!("_{name}"));
    }
    let path = std::env::temp_dir().join(format!("pod report {}.txt", std::process::id()));
    std::fs::write(&path, "text").unwrap();
    let url = url::Url::from_file_path(&path).unwrap();
    assert!(local_report_path(url.as_str()).is_some());
    assert!(local_report_path(path.to_str().unwrap()).is_some());
    assert!(is_safe_opener_target(path.canonicalize().unwrap().to_str().unwrap()));
    for denied in [r"\\server\share\a.txt", r"\\.\pipe\test", r"C:\folder\a:stream.txt", "file://server/share/x"] {
        assert!(!is_safe_opener_target(denied));
        assert!(local_report_path(denied).is_none());
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn artifact_id_and_cache_paths_block_traversal_and_nul() {
    use clarp_core::links::{safe_cache_file_path, validate_artifact_id};
    use std::path::Path;

    for bad in ["", ".", "..", "../escape", "a/b", "a\\b", "a\0b", "x..y", "id\nnext"] {
        assert!(validate_artifact_id(bad).is_err(), "must reject {bad:?}");
        assert!(safe_cache_file_path(Path::new("/cache"), "artifacts", bad, "a.pdf", "doc.pdf").is_err());
    }
    assert!(validate_artifact_id("art_123-abc.v1").is_ok());
    let resolved = safe_cache_file_path(Path::new("/cache"), "artifacts", "art_123", "../../-evil.pdf", "doc.pdf").unwrap();
    assert!(resolved.starts_with(Path::new("/cache/artifacts")));
    assert_eq!(resolved.file_name().and_then(|n| n.to_str()), Some("evil.pdf"));
}

#[test]
fn opener_target_and_artifact_safety_reject_flags_schemes_and_executables() {
    use clarp_core::links::{
        WebViewNavigation, classify_webview_navigation, is_safe_openable_artifact,
        is_safe_opener_target,
    };

    for ok in ["https://example.com/a", "http://127.0.0.1:7690/x", "mailto:ops@example.com", if cfg!(windows) { r"C:\Temp\report.pdf" } else { "/tmp/report.pdf" }, if cfg!(windows) { "file:///C:/Temp/a.pdf" } else { "file:///tmp/a.pdf" }] {
        assert!(is_safe_opener_target(ok), "should allow {ok}");
    }
    for bad in [
        "",
        "   ",
        "--help",
        "-e",
        "javascript:alert(1)",
        "data:text/html,<script>",
        "ssh://host",
        "file://remote/share/a.exe",
        "relative/path.pdf",
        "https://example.com/\nfoo",
        "https://example.com/\0foo",
    ] {
        assert!(!is_safe_opener_target(bad), "must reject {bad:?}");
    }

    assert!(is_safe_openable_artifact("report.pdf", b"%PDF-1.7\n..."));
    assert!(is_safe_openable_artifact("clip.mp4", b"\x00\x00\x00\x18ftypmp42"));
    assert!(!is_safe_openable_artifact("evil.desktop", b"[Desktop Entry]\nExec=id"));
    assert!(!is_safe_openable_artifact("run.command", b"#!/bin/sh\nid"));
    assert!(!is_safe_openable_artifact("page.html", b"<html><script>alert(1)</script></html>"));
    assert!(!is_safe_openable_artifact("fake.txt", b"#!/bin/sh\nrm -rf ~"));
    assert!(!is_safe_openable_artifact("fake.pdf", b"\x7fELF\x02\x01\x01"));
    assert!(!is_safe_openable_artifact("fake.txt", b"[Desktop Entry]\nExec=id"));

    let allowed = "http://127.0.0.1:41234/form/abc123";
    assert_eq!(classify_webview_navigation(allowed, allowed), WebViewNavigation::Allow);
    assert_eq!(classify_webview_navigation("http://127.0.0.1:41234/form/abc123#sec", allowed), WebViewNavigation::Allow);
    assert_eq!(classify_webview_navigation("about:blank", allowed), WebViewNavigation::Allow);
    assert_eq!(classify_webview_navigation("https://docs.example.com", allowed), WebViewNavigation::OpenExternal);
    assert_eq!(classify_webview_navigation("http://127.0.0.1:41234/form/other", allowed), WebViewNavigation::OpenExternal);
    assert_eq!(classify_webview_navigation("file:///etc/passwd", allowed), WebViewNavigation::Deny);
    assert_eq!(classify_webview_navigation("javascript:alert(1)", allowed), WebViewNavigation::Deny);
    assert_eq!(classify_webview_navigation("data:text/html,hi", allowed), WebViewNavigation::Deny);
    assert_eq!(classify_webview_navigation("custom-app://launch", allowed), WebViewNavigation::Deny);
}
