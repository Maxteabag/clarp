use super::*;
use serde_json::json;
use crate::sse::SseParser;

#[test]
fn org_config_strips_plaintext_tokens_and_clears_scim_on_sign_out_and_url_switch() {
    let mut settings = Settings::in_memory();
    // Simulate legacy plaintext tokens written by an older version.
    settings.set(ORG_ACCESS_TOKEN_KEY, "legacy_at");
    settings.set(ORG_REFRESH_TOKEN_KEY, "legacy_rt");
    settings.set(ORG_SCIM_TOKEN_KEY, "legacy_scim");

    let mut cfg = OrgConfig {
        base_url: "https://org.acme.test///".into(),
        access_token: "pod_at_123".into(),
        refresh_token: "pod_rt_456".into(),
        org_name: "Acme Corp".into(),
        org_id: "org_abc".into(),
        user_id: "usr_1".into(),
        role: "org_owner".into(),
        device_id: "dev_9".into(),
        scim_token: "pod_scim_xyz".into(),
    };
    cfg.save(&mut settings);

    assert_eq!(settings.string(ORG_BASE_URL_KEY, ""), "https://org.acme.test");
    assert_eq!(settings.get(ORG_ACCESS_TOKEN_KEY), None, "access_token must never be serialized to plaintext settings.json");
    assert_eq!(settings.get(ORG_REFRESH_TOKEN_KEY), None, "refresh_token must never be serialized to plaintext settings.json");
    assert_eq!(settings.get(ORG_SCIM_TOKEN_KEY), None, "scim_token must never be serialized to plaintext settings.json");
    assert_eq!(settings.string(ORG_NAME_KEY, ""), "Acme Corp");
    assert_eq!(settings.string(ORG_ID_KEY, ""), "org_abc");
    assert_eq!(settings.string(ORG_USER_ID_KEY, ""), "usr_1");
    assert_eq!(settings.string(ORG_ROLE_KEY, ""), "org_owner");

    // Secrets round-trip via the keyring payload helper, bound to the normalized base URL.
    assert_eq!(org_credential_key("https://org.acme.test/"), "org-session:https://org.acme.test");
    let encoded = cfg.encode_secrets();
    let mut reloaded = OrgConfig::load(&settings);
    assert_eq!(reloaded.base_url, "https://org.acme.test");
    assert!(reloaded.access_token.is_empty());
    assert!(reloaded.refresh_token.is_empty());
    assert!(reloaded.scim_token.is_empty());
    assert!(reloaded.apply_secrets_json(&encoded));
    assert_eq!(reloaded.access_token, "pod_at_123");
    assert_eq!(reloaded.refresh_token, "pod_rt_456");
    assert_eq!(reloaded.scim_token, "pod_scim_xyz");
    assert!(reloaded.is_org_owner());
    assert!(reloaded.is_org_admin());

    // Switching base_url must clear stale tokens so credentials cannot leak to another server.
    assert!(reloaded.switch_base_url("https://other.example/", &mut settings));
    assert_eq!(reloaded.base_url, "https://other.example");
    assert!(reloaded.access_token.is_empty());
    assert!(reloaded.refresh_token.is_empty());
    assert!(reloaded.scim_token.is_empty());
    assert!(reloaded.user_id.is_empty());
    assert!(reloaded.org_id.is_empty());

    // Sign out / revoke device must also clear scim_token in memory and settings.
    cfg.clear_auth(&mut settings);
    assert!(cfg.access_token.is_empty());
    assert!(cfg.refresh_token.is_empty());
    assert!(cfg.scim_token.is_empty(), "scim_token must be cleared on sign out / revoke");
    assert!(cfg.user_id.is_empty());
    assert!(cfg.role.is_empty());
    assert!(cfg.device_id.is_empty());
    assert_eq!(settings.get(ORG_SCIM_TOKEN_KEY), None);
}

#[test]
fn pod_org_join_deep_link_and_raw_code_parser() {
    let deep = parse_org_join_link(
        "pod://org-join?org_id=org_123&code=code_abcdef&url=https%3A%2F%2Forg.acme.test%2F",
    );
    assert_eq!(deep.code, "code_abcdef");
    assert_eq!(deep.org_id.as_deref(), Some("org_123"));
    assert_eq!(deep.server_url.as_deref(), Some("https://org.acme.test"));

    // Unsafe URL schemes or userinfo in org-join links are rejected.
    let bad_scheme = parse_org_join_link("pod://org-join?code=c1&url=file%3A%2F%2F%2Fetc%2Fpasswd");
    assert_eq!(bad_scheme.server_url, None);
    let userinfo = parse_org_join_link("pod://org-join?code=c1&url=https%3A%2F%2Fuser%3Apass%40evil.test");
    assert_eq!(userinfo.server_url, None);

    let no_url = parse_org_join_link("pod://org-join?org_id=org_999&code=code_xyz");
    assert_eq!(no_url.code, "code_xyz");
    assert_eq!(no_url.org_id.as_deref(), Some("org_999"));
    assert_eq!(no_url.server_url, None);

    let raw = parse_org_join_link("  code_direct_token  ");
    assert_eq!(raw.code, "code_direct_token");
    assert_eq!(raw.org_id, None);
    assert_eq!(raw.server_url, None);

    let empty = parse_org_join_link("   ");
    assert!(empty.code.is_empty());
}

#[test]
fn dlp_redaction_summary_formatting() {
    assert_eq!(
        format_dlp_redaction_summary(0, &[]),
        "DLP scrubber: 0 secrets or local paths detected (clean handoff)."
    );
    assert_eq!(
        format_dlp_redaction_summary(1, &["summary".into()]),
        "DLP scrubber redacted 1 sensitive item in: summary."
    );
    assert_eq!(
        format_dlp_redaction_summary(
            4,
            &["summary".into(), "transcript[0].text".into()]
        ),
        "DLP scrubber redacted 4 sensitive items in: summary, transcript[0].text."
    );
}

#[test]
fn request_builder_constructs_urls_headers_and_bodies() {
    let api = OrgApiBuilder::new("https://org.acme.test/", "tok_abc");

    let health = api.healthz();
    assert_eq!(health.method, "GET");
    assert_eq!(health.url, "https://org.acme.test/healthz");
    assert!(health.headers.is_empty());

    let bundle = api.get_bundle(Some("\"deadbeef\""));
    assert_eq!(bundle.url, "https://org.acme.test/v1/bundle");
    assert!(bundle
        .headers
        .contains(&("Authorization".into(), "Bearer tok_abc".into())));
    assert!(bundle
        .headers
        .contains(&("If-None-Match".into(), "\"deadbeef\"".into())));

    let artifacts = api.list_artifacts(Some("group:sales"), Some("Q4 deck"));
    assert_eq!(
        artifacts.url,
        "https://org.acme.test/v1/artifacts?scope=group%3Asales&q=Q4+deck"
    );

    let all_artifacts = api.list_artifacts(Some("all"), None);
    assert_eq!(all_artifacts.url, "https://org.acme.test/v1/artifacts");

    let live = api.room_events("room_1", None);
    assert!(!live.headers.iter().any(|(name, _)| name == "Last-Event-ID"));
    let empty = api.room_events("room_1", Some(0));
    assert!(empty.headers.contains(&("Last-Event-ID".into(), "0".into())));
    assert!(empty.headers.contains(&("X-Pod-Room-State".into(), "1".into())));
    let events = api.room_events("room_1", Some(42));
    assert_eq!(events.url, "https://org.acme.test/v1/rooms/room_1/events");
    assert!(events
        .headers
        .contains(&("Last-Event-ID".into(), "42".into())));
    assert!(events
        .headers
        .contains(&("Accept".into(), "text/event-stream".into())));

    let skill = api.publish_skill("sales-rfp", "1.0.0", "group:sales", "hello world");
    let skill_body = skill.body.expect("body");
    assert_eq!(
        skill_body["sha256"].as_str(),
        Some("b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9")
    );

    let approval = api.resolve_approval("apr_7", true, Some("looks good"));
    assert_eq!(
        approval.url,
        "https://org.acme.test/v1/approvals/apr_7/resolve"
    );
    let apr_body = approval.body.expect("body");
    assert_eq!(apr_body["approved"], json!(true));
    assert_eq!(apr_body["decision"], json!("approved"));
    assert_eq!(apr_body["note"], json!("looks good"));

    let scim = api.scim_deactivate_user("pod_scim_secret", "usr_42", false);
    assert_eq!(scim.method, "PATCH");
    assert_eq!(scim.url, "https://org.acme.test/scim/v2/Users/usr_42");
    assert!(scim
        .headers
        .contains(&("Authorization".into(), "Bearer pod_scim_secret".into())));
    assert_eq!(scim.body, Some(json!({ "active": false })));
}

#[test]
fn response_parsers_handle_bundle_rooms_agents_approvals_and_audit() {
    let bundle_json = json!({
        "org_id": "org_1",
        "revision": 7,
        "issued_at": 1700000000000i64,
        "user_id": "usr_1",
        "groups": ["sales", "engineering"],
        "effective_classification": "confidential_local",
        "require_local_stt": true,
        "org_rules": [{"id": "no-ext", "text": "No external email", "enforcement": "deny"}],
        "group_rules": [{"group_slug": "sales", "id": "rfp", "text": "Review pricing", "enforcement": "approval_required"}],
        "denied_tools": ["shell_rm"],
        "denied_domains": ["pastebin.com"],
        "skills": [{"name": "sales-rfp", "version": "1.0.0", "scope": "group:sales", "content": "# RFP", "sha256": "abc"}],
        "mcp_servers": [{"id": "hubspot", "name": "HubSpot", "transport": "streamable_http", "url": "https://mcp.test", "scope": "group:sales", "policy": "approved", "requires_approval_tools": ["send_email"]}],
        "signature": "sig_b64"
    });
    let bundle = parse_signed_bundle(bundle_json.as_object().unwrap(), Some("\"e1\"".into()));
    assert_eq!(bundle.revision, 7);
    assert_eq!(bundle.effective_classification, "confidential_local");
    assert!(bundle.require_local_stt);
    assert_eq!(bundle.org_rules.len(), 1);
    assert_eq!(bundle.group_rules[0].group_slug.as_deref(), Some("sales"));
    assert_eq!(bundle.skills[0].name, "sales-rfp");
    assert_eq!(bundle.mcp_servers[0].requires_approval_tools, vec!["send_email"]);

    let transfer_json = json!({
        "agent_id": "agt_1",
        "name": "Sales Helper",
        "group_slug": "sales",
        "mode": "scrubbed_history",
        "summary": "Clean summary",
        "redactions_count": 3,
        "redacted_fields": ["summary", "transcript[0].text"],
        "created_at": 1700000001000i64
    });
    let transfer = parse_agent_transfer_result(transfer_json.as_object().unwrap());
    assert_eq!(transfer.agent_id, "agt_1");
    assert_eq!(transfer.redactions_count, 3);
    assert_eq!(transfer.redacted_fields.len(), 2);

    let audit_json = json!({
        "entries": [{
            "seq": 1,
            "ts_ms": 1700000000000i64,
            "actor_user_id": "usr_1",
            "action": "auth.bootstrap",
            "resource": "usr_1",
            "outcome": "success",
            "prev_hash": "0000",
            "entry_hash": "abcd",
            "metadata": {"device_id": "dev_1"}
        }]
    });
    let entries = parse_audit_list(audit_json.as_object().unwrap());
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].action, "auth.bootstrap");
    assert_eq!(entries[0].entry_hash, "abcd");

    let mut parser = SseParser::default();
    let raw_sse = b"event: message\nid: 5\ndata: {\"id\":\"msg_1\",\"seq\":5,\"room_id\":\"room_1\",\"from_user_id\":\"usr_1\",\"from_display_name\":\"Alice\",\"trust_tier\":\"internal\",\"body\":\"Hello room\",\"mentions\":[],\"hop_count\":0,\"artifacts\":[],\"ts_ms\":100,\"org_signature\":\"sig\"}\n\nevent: room-stopped\nid: 5\ndata: {\"room_id\":\"room_1\",\"stopped\":true,\"stopped_by\":\"usr_1\",\"ts_ms\":200}\n\n";
    let events: Vec<OrgRoomStreamEvent> = parser
        .feed(raw_sse)
        .iter()
        .filter_map(parse_room_stream_event)
        .collect();
    assert_eq!(events.len(), 2);
    match &events[0] {
        OrgRoomStreamEvent::Message(m) => {
            assert_eq!(m.seq, 5);
            assert_eq!(m.from_display_name, "Alice");
            assert_eq!(m.trust_tier, "internal");
        }
        _ => panic!("expected message event"),
    }
    match &events[1] {
        OrgRoomStreamEvent::RoomStopped { room_id, stopped_by, .. } => {
            assert_eq!(room_id, "room_1");
            assert_eq!(stopped_by, "usr_1");
        }
        _ => panic!("expected room-stopped event"),
    }
}

#[test]
fn join_links_keep_the_target_for_both_mobile_schemes() {
    let canonical = parse_org_join_link(
        "pod://org-join?org_id=org_123&code=in_42&url=https%3A%2F%2Forg.example.org%2F",
    );
    for prefix in ["clarp://org-join", "pod:///org-join", "CLARP:/org-join"] {
        let link = format!("{prefix}?org=org_123&invite_code=in_42&org_url=https%3A%2F%2Forg.example.org%2F");
        assert_eq!(parse_org_join_link(&link), canonical);
    }
}

#[test]
fn never_redeem_a_malformed_link_as_a_raw_code_at_the_current_server() {
    for link in [
        "pod://org-join?code=a&url=https%3A%2F%2Fuser%40org.example.org",
        "pod://org-join?code=a&url=file:///not-a-server",
        "pod://org-join?code=a&url=https%3A%2F%2Forg.example.org%3Fv%3D1",
        "pod://org-join?code=a&invite=b",
        "clarp://org-join?code=a&server=https://one.example.org&url=https://two.example.org",
        "pod://pair?code=a",
        "https://org.example.org/join?code=a",
    ] {
        assert!(parse_org_join_link(link).code.is_empty(), "{link}");
    }
}

#[test]
fn sign_in_entry_honors_the_intended_host_mode() {
    let personal = sign_in_target("org.example.org", false).unwrap();
    assert_eq!(personal.base_url, "https://org.example.org");
    assert!(!personal.add_host);
    for scheme in ["pod", "clarp"] {
        let raw = format!("{scheme}://org-sso?url=org.example.org&managed=no");
        assert_eq!(sign_in_target(&raw, true).as_ref(), Some(&personal));
        let managed = format!("{scheme}://org-sso?org_url=https%3A%2F%2Forg.example.org");
        assert_eq!(sign_in_target(&managed, false), sign_in_target("org.example.org", true));
        assert!(sign_in_target(&managed, false).unwrap().add_host);
    }
    for bad in [
        "pod://org-sso?url=one.example.org&server=two.example.org",
        "pod://org-sso?url=one.example.org&managed=maybe",
        "pod://org-sso?url=one.example.org&managed=0&managed=1",
        "pod://org-sso/path?url=one.example.org",
        "clarp://org-join?code=example",
        "https://member@org.example.org",
    ] {
        assert!(sign_in_target(bad, false).is_none(), "{bad}");
    }
}

#[test]
fn room_state_supports_old_pause_events_and_silent_snapshots() {
    let raw = br#"event: room-stopped
data: {"room_id":"r"}

event: room-stopped
data: {"room_id":"r","stopped":false,"snapshot":true}

"#;
    let events = SseParser::default().feed(raw);
    assert_eq!(events.len(), 2);
    assert!(matches!(
        parse_room_stream_event(&events[0]),
        Some(OrgRoomStreamEvent::RoomStopped { stopped: true, snapshot: false, .. })
    ));
    assert!(matches!(
        parse_room_stream_event(&events[1]),
        Some(OrgRoomStreamEvent::RoomStopped { stopped: false, snapshot: true, .. })
    ));
}

#[test]
fn shared_invitations_keep_one_destination_and_escape_the_deployment_path() {
    let mut invitation = OrgInviteCreated {
        invite_id: "i".into(),
        code: "example".into(),
        join_url: "pod://org-join?org_id=studio&code=example".into(),
    };
    let base = "https://org.example.org:8443/team+one";
    let shared = invitation.url_for_sharing(base);
    assert_eq!(parse_org_join_link(&shared).server_url.as_deref(), Some(base));
    assert!(shared.contains("%2B"));
    assert_eq!(invitation.url_for_sharing("https://org.example.org?key=private"), invitation.join_url);
    for alias in ["url", "org_url", "server", "baseUrl", "%75rl"] {
        invitation.join_url = format!("clarp://org-join?code=example&{alias}=https%3A%2F%2Fother.example.org");
        assert_eq!(invitation.url_for_sharing(base), invitation.join_url);
    }
}
