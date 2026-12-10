use clarp_core::settings::*;

#[test]
fn base_urls_normalise_like_the_cpp_client() {
    assert_eq!(normalized_base_url("  https://host:7699//  "), "https://host:7699");
    assert_eq!(normalized_base_url(""), "http://127.0.0.1:7690");
}

#[test]
fn default_token_prefers_clarp_host_config_and_falls_back_to_legacy_clarp() {
    let dir = std::env::temp_dir().join(format!("clarp-config-discovery-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let legacy = dir.join("clarp");
    let rust_host = dir.join("clarp-host");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("config.toml"), "auth_token = \"legacy_tok\"\n").unwrap();

    assert_eq!(default_token_in(&dir), "legacy_tok", "falls back to legacy config when clarp-host does not exist");

    std::fs::create_dir_all(&rust_host).unwrap();
    std::fs::write(rust_host.join("config.toml"), "auth_token = \"rust_tok\"\n").unwrap();
    assert_eq!(default_token_in(&dir), "rust_tok", "prefers clarp-host config over legacy config");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_config_token_is_read_from_auth_token() {
    assert_eq!(token_from_config("name = \"x\"\n  auth_token = \"cld_123\"\n"), "cld_123");
    assert_eq!(token_from_config("# auth_token = \"no\"\n"), "");
}

#[test]
fn settings_survive_a_reload() {
    let dir = std::env::temp_dir().join(format!("clarp-settings-{}", std::process::id()));
    let path = dir.join("settings.json");
    let mut settings = Settings::at(&path);
    settings.set("conversation/showWhenReady", true);
    settings.set("connection/baseUrl", "http://h:1");
    let reloaded = Settings::at(&path);
    assert!(reloaded.boolean("conversation/showWhenReady", false));
    assert_eq!(reloaded.string("connection/baseUrl", ""), "http://h:1");
    assert_eq!(reloaded.integer("missing", 7), 7);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn draft_keys_are_scoped_to_host_and_session() {
    let a = draft_scope_key("http://h:1/", "rachel");
    assert_eq!(a, draft_scope_key("http://h:1", "rachel"), "trailing slash is not a different Host");
    assert_ne!(a, draft_scope_key("http://h:2", "rachel"));
    assert_ne!(a, draft_scope_key("http://h:1", "bella"));
    assert!(a.starts_with("composerDrafts/") && a.len() == "composerDrafts/".len() + 64);
}

#[test]
fn two_windows_writing_settings_keep_each_others_changes() {
    let path = std::env::temp_dir().join(format!("clarp-settings-merge-{}.json", std::process::id()));
    std::fs::remove_file(&path).ok();
    let mut first = clarp_core::settings::Settings::at(&path);
    let mut second = clarp_core::settings::Settings::at(&path);
    first.set("drafts/a", "from the first window");
    second.set("drafts/b", "from the second window");
    first.remove("missing");
    second.set("drafts/a2", 2);
    first.remove("drafts/b");
    let reopened = clarp_core::settings::Settings::at(&path);
    assert_eq!(reopened.string("drafts/a", ""), "from the first window", "not erased by the second window's save");
    assert_eq!(reopened.integer("drafts/a2", 0), 2);
    assert_eq!(reopened.string("drafts/b", "gone"), "gone", "a removal from another window applies too");
    std::fs::remove_file(&path).ok();
}

/// The local administrator token only ever goes to a Host on this machine
/// (main 9a3c1208, C++ `defaultToken(baseUrl)`).
#[test]
fn the_admin_token_only_goes_to_loopback_hosts() {
    use clarp_core::settings::is_loopback_url;
    for local in ["http://127.0.0.1:7682", "http://localhost:7682", "http://LOCALHOST", "http://127.8.9.10:1", "http://[::1]:7682"] {
        assert!(is_loopback_url(local), "{local}");
    }
    for remote in ["http://192.168.1.5:7682", "https://clarp.example.com", "http://100.64.0.1:7682", "http://localhost.example.com", "not a url", ""] {
        assert!(!is_loopback_url(remote), "{remote}");
    }
    assert_eq!(clarp_core::settings::default_token("https://clarp.example.com"), "");
}

#[test]
fn revision_bumps_on_set_and_remove() {
    let mut settings = Settings::in_memory();
    let r0 = settings.revision();
    settings.set("diagnostics/scrollDashcam", true);
    let r1 = settings.revision();
    assert!(r1 != r0);
    settings.remove("diagnostics/scrollDashcam");
    let r2 = settings.revision();
    assert!(r2 != r1);
}

#[test]
fn scroll_on_send_defaults_to_false_and_survives_reload() {
    let dir = std::env::temp_dir().join(format!("clarp-settings-scroll-on-send-{}", std::process::id()));
    let path = dir.join("settings.json");
    let mut settings = Settings::at(&path);
    assert!(!clarp_core::prefs::flag(&settings, "scrollonsend"));
    assert!(!settings.boolean("conversation/scrollOnSend", false));

    clarp_core::prefs::set_text(&mut settings, "scrollonsend", "true").unwrap();
    let reloaded = Settings::at(&path);
    assert!(clarp_core::prefs::flag(&reloaded, "scrollonsend"));
    assert!(reloaded.boolean("conversation/scrollOnSend", false));
    std::fs::remove_dir_all(dir).unwrap();
}

#[cfg(unix)]
#[test]
fn settings_file_is_written_with_0600_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("clarp-settings-perms-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("settings.json");
    let mut settings = Settings::at(&path);
    settings.set("connection/baseUrl", "http://127.0.0.1:7690");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "settings.json must be owner-only 0600, got {mode:#o}");
    std::fs::remove_dir_all(dir).unwrap();
}
