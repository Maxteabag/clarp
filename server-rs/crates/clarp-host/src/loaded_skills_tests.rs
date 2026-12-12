//! Tests for `host_mode: self_hosted | managed`, `GET /server-info`, `GET /agent-model-options`,
//! `GET /skills/loaded`, and `GET /mcp/loaded`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::os::unix::fs::symlink;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use clarp_org::{
    ModelProfile, OrgMcpServer, OrgSkill, PolicyBundle, RoutingPolicy, encode_base64, sha256_hex,
};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use crate::config::{Config, GatewayConfig};
use crate::edge::{HOST_CONTRACT, router};
use crate::loaded_skills::{collect_loaded_mcp, collect_loaded_skills, parse_skill_frontmatter};
use crate::mcp::loaded_personal_metadata;

fn make_signed_managed_bundle(
    allow_raw_models: bool,
) -> (Value, String, PolicyBundle) {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let pub_b64 = encode_base64(pair.public_key().as_ref());

    let org_skill_body = "---\nname: org-compliance\ndescription: Mandatory compliance checks\n---\n# Compliance\n";
    let group_skill_body = "---\nname: sales-playbook\ndescription: Sales team pricing guide\n---\n# Sales\n";

    let bundle = PolicyBundle {
        org_id: "acme-corp".to_string(),
        revision: 7,
        issued_at: 1_765_000_000_000,
        user_id: "usr-ada".to_string(),
        groups: vec!["sales".to_string()],
        effective_classification: "internal".to_string(),
        require_local_stt: false,
        managed_mode: true,
        routing: Some(RoutingPolicy {
            managed_mode: true,
            gateway_url: "https://gw.acme.test".to_string(),
            allow_raw_models,
            dlp_fallback_profile: Some("pod-private".to_string()),
            profiles: vec![
                ModelProfile {
                    id: "pod-balanced".to_string(),
                    label: "Fördjupning".to_string(),
                    description: "General enterprise profile".to_string(),
                    default: true,
                    local_only: false,
                    supports_effort: true,
                    upstream_model: Some("private/engine".into()),
                },
                ModelProfile {
                    id: "pod-private".to_string(),
                    label: "Private".to_string(),
                    description: "Confidential on-prem model".to_string(),
                    default: false,
                    local_only: true,
                    supports_effort: false,
                    upstream_model: None,
                },
            ],
        }),
        org_rules: Vec::new(),
        group_rules: Vec::new(),
        denied_tools: Vec::new(),
        denied_domains: Vec::new(),
        skills: vec![
            OrgSkill {
                name: "org-compliance".to_string(),
                version: "2.1.0".to_string(),
                scope: "org".to_string(),
                content: org_skill_body.to_string(),
                sha256: sha256_hex(org_skill_body.as_bytes()),
                description: "Mandatory org compliance".to_string(),
                policy: "required".to_string(),
                locked: true,
                enabled: true,
            },
            OrgSkill {
                name: "sales-playbook".to_string(),
                version: "1.3.0".to_string(),
                scope: "group:sales".to_string(),
                content: group_skill_body.to_string(),
                sha256: sha256_hex(group_skill_body.as_bytes()),
                description: String::new(),
                policy: "approved".to_string(),
                locked: false,
                enabled: true,
            },
        ],
        mcp_servers: vec![
            OrgMcpServer {
                id: "hubspot".to_string(),
                name: "HubSpot CRM".to_string(),
                transport: "streamable_http".to_string(),
                url: Some("https://secret-upstream.internal/mcp".to_string()),
                command: None,
                args: Vec::new(),
                scope: "group:sales".to_string(),
                policy: "required".to_string(),
                requires_approval_tools: Vec::new(),
                description: "Customer CRM".to_string(),
                locked: true,
                auth_mode: "oauth".to_string(),
                allowed_tools: vec!["lookup_crm".to_string()],
                enabled: true,
            },
            OrgMcpServer {
                id: "jira".to_string(),
                name: "Jira".to_string(),
                transport: "streamable_http".to_string(),
                url: Some("https://jira.internal/mcp".to_string()),
                command: None,
                args: Vec::new(),
                scope: "org".to_string(),
                policy: "approved".to_string(),
                requires_approval_tools: Vec::new(),
                description: "Issue tracker".to_string(),
                locked: false,
                auth_mode: String::new(),
                allowed_tools: Vec::new(),
                enabled: true,
            },
            OrgMcpServer {
                id: "denied-srv".to_string(),
                name: "Denied Server".to_string(),
                transport: "streamable_http".to_string(),
                url: Some("https://banned.internal/mcp".to_string()),
                command: None,
                args: Vec::new(),
                scope: "org".to_string(),
                policy: "denied".to_string(),
                requires_approval_tools: Vec::new(),
                description: "Should not appear".to_string(),
                locked: true,
                auth_mode: "bearer".to_string(),
                allowed_tools: Vec::new(),
                enabled: false,
            },
        ],
        signature: String::new(),
    };

    let mut val = serde_json::to_value(&bundle).unwrap();
    let payload = clarp_org::canonical_bundle_payload(&val).unwrap();
    let sig = pair.sign(&payload);
    val.as_object_mut()
        .unwrap()
        .insert("signature".to_string(), Value::String(encode_base64(sig.as_ref())));
    (val, pub_b64, bundle)
}

async fn get_json(app: crate::edge::App, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .uri(uri)
        .header("host", "127.0.0.1:7690")
        .body(Body::empty())
        .unwrap();
    let mut req = req;
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            55555,
        ))));
    let resp = router(app).oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

#[test]
fn gateway_toml_config_parses_profiles_and_redacts_api_key_in_debug() {
    let tmp = std::env::temp_dir().join(format!(
        "clarp-gw-cfg-{}-{}",
        std::process::id(),
        crate::ids::hex(6)
    ));
    fs::create_dir_all(&tmp).unwrap();
    let cfg_path = tmp.join("config.toml");
    fs::write(
        &cfg_path,
        r#"
[gateway]
enabled = true
base_url = "https://gw.example.test/"
api_key = "gw-secret-key-999"
dlp_fallback_profile = "pod-private"
managed_mode = true
org_name = "Acme Corp"

[[gateway.profiles]]
id = "pod-balanced"
label = "Balanced"
description = "Default model"
default = true
local_only = false
supports_effort = true

[[gateway.profiles]]
id = "pod-private"
label = "Private"
description = "Confidential local model"
default = false
local_only = true
"#,
    )
    .unwrap();

    let at = tmp.to_str().unwrap();
    let args = ["--data", at, "--run", at, "--cwd", at, "--config", at].map(String::from);
    let config = Config::from_args(args.into_iter()).unwrap();
    assert!(config.gateway.enabled);
    assert_eq!(config.gateway.base_url, "https://gw.example.test");
    assert_eq!(config.gateway.api_key(), "gw-secret-key-999");
    assert_eq!(
        config.gateway.dlp_fallback_profile.as_deref(),
        Some("pod-private")
    );
    assert!(config.gateway.managed_mode);
    assert_eq!(config.gateway.org_name.as_deref(), Some("Acme Corp"));
    assert_eq!(config.gateway.profiles.len(), 2);
    assert!(config.gateway.profiles[0].default);
    assert!(config.gateway.profiles[1].local_only);
    assert!(config.gateway.profiles[0].supports_effort);
    assert!(!config.gateway.profiles[1].supports_effort);

    let dbg = format!("{:?}", config.gateway);
    assert!(!dbg.contains("gw-secret-key-999"));
    assert!(dbg.contains("[redacted]"));

    // Non-loopback plain http:// must be rejected.
    fs::write(
        &cfg_path,
        "[gateway]\nenabled = true\nbase_url = \"http://gateway.public.example\"\n",
    )
    .unwrap();
    let args2 = ["--data", at, "--run", at, "--cwd", at, "--config", at].map(String::from);
    assert!(Config::from_args(args2.into_iter()).is_err());

    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn server_info_and_model_options_switch_between_self_hosted_and_managed() {
    let place = crate::unkept::at_the_port::place("host-mode-modes");
    let mut app = place.app().await;

    // 1. Default self-hosted: host_mode == "self_hosted", no gateway provider, contract == HOST_CONTRACT.
    let (status, info) = get_json(app.clone(), "/server-info").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["host_mode"], json!("self_hosted"));
    assert!(info.get("managed_org_name").is_none());
    assert_eq!(info["routing_profiles"], json!([]));
    assert_eq!(info["contract"]["host"], json!(HOST_CONTRACT));
    let feats: Vec<&str> = info["capabilities"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(feats.contains(&"host_mode_managed"));
    assert!(feats.contains(&"gateway_backend"));
    assert!(feats.contains(&"loaded_skills"));

    let (status, opts) = get_json(app.clone(), "/agent-model-options").await;
    assert_eq!(status, StatusCode::OK);
    let providers = opts["providers"].as_object().unwrap();
    assert!(providers.contains_key("claude"));
    assert!(!providers.contains_key("gateway"));

    // 2. Self-hosted with [gateway] configured: exposes gateway ALONGSIDE raw CLI backends.
    let mut cfg = (*app.config).clone();
    let mut gw = GatewayConfig::default();
    gw.enabled = true;
    gw.base_url = "https://gw.self.test".to_string();
    gw.dlp_fallback_profile = Some("pod-private".to_string());
    gw.profiles = vec![ModelProfile {
        id: "pod-fast".to_string(),
        label: "Fast".to_string(),
        description: "Quick profile".to_string(),
        default: true,
        local_only: false,
        supports_effort: false,
        upstream_model: None,
    }];
    cfg.gateway = gw;
    app.config = std::sync::Arc::new(cfg);
    app.models.forget();

    let (status, info) = get_json(app.clone(), "/server-info").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["host_mode"], json!("self_hosted"));
    assert_eq!(info["routing_profiles"].as_array().unwrap().len(), 1);

    let (status, opts) = get_json(app.clone(), "/agent-model-options").await;
    assert_eq!(status, StatusCode::OK);
    let providers = opts["providers"].as_object().unwrap();
    assert!(providers.contains_key("gateway"));
    assert!(providers.contains_key("claude"));

    // 3. Verified clarp_org bundle enables managed mode with allow_raw_models == false:
    //    ONLY "gateway" is exposed, raw CLI backends are hidden!
    let (signed_json, pub_b64, _) = make_signed_managed_bundle(false);
    app.org.install_verified(&signed_json, &pub_b64).unwrap();

    let (status, info) = get_json(app.clone(), "/server-info").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(info["host_mode"], json!("managed"));
    assert_eq!(info["managed_org_name"], json!("acme-corp"));
    assert_eq!(info["routing_profiles"].as_array().unwrap().len(), 2);

    let (status, opts) = get_json(app.clone(), "/agent-model-options").await;
    assert_eq!(status, StatusCode::OK);
    let providers = opts["providers"].as_object().unwrap();
    assert_eq!(providers.len(), 1);
    assert!(providers.contains_key("gateway"));
    assert!(!providers.contains_key("claude"));
    let gw_models: Vec<&str> = providers["gateway"]["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert_eq!(gw_models, vec!["pod-balanced", "pod-private"]);

    let models = &providers["gateway"]["models"];
    assert_eq!(models[0]["label"], "Fördjupning");
    assert_eq!(models[0]["supports_effort"], true);
    assert_eq!(
        models[0]["supported_efforts"],
        json!(["low", "medium", "high"])
    );
    assert_eq!(models[0]["default_effort"], "medium");
    assert_eq!(models[1]["supports_effort"], false);
    assert_eq!(models[1]["supported_efforts"], json!([]));
    assert!(models[1]["default_effort"].is_null());
    assert_eq!(info["routing_profiles"][0]["supports_effort"], true);
    assert_eq!(info["routing_profiles"][1]["supports_effort"], false);
    assert!(!info.to_string().contains("private/engine"));
    assert!(!opts.to_string().contains("private/engine"));

    // 4. Managed mode with allow_raw_models == true exposes both gateway and raw CLI backends.
    let (mut signed_allow, pub_allow, _) = make_signed_managed_bundle(true);
    // Re-sign with higher revision so monotonic revision check accepts it.
    let mut b: PolicyBundle = serde_json::from_value(signed_allow.clone()).unwrap();
    b.revision = 8;
    b.signature = String::new();
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let pub_allow2 = encode_base64(pair.public_key().as_ref());
    let _ = pub_allow;
    signed_allow = serde_json::to_value(&b).unwrap();
    let payload = clarp_org::canonical_bundle_payload(&signed_allow).unwrap();
    let sig = pair.sign(&payload);
    signed_allow
        .as_object_mut()
        .unwrap()
        .insert("signature".to_string(), Value::String(encode_base64(sig.as_ref())));
    app.org.install_verified(&signed_allow, &pub_allow2).unwrap();

    let (status, opts) = get_json(app.clone(), "/agent-model-options").await;
    assert_eq!(status, StatusCode::OK);
    let providers = opts["providers"].as_object().unwrap();
    assert!(providers.contains_key("gateway"));
    assert!(providers.contains_key("claude"));
}

#[test]
fn loaded_skills_and_mcp_merge_all_sources_dedup_symlinks_and_leak_zero_secrets_or_paths() {
    let tmp = std::env::temp_dir().join(format!(
        "clarp-loaded-skills-{}-{}",
        std::process::id(),
        crate::ids::hex(6)
    ));
    let home = tmp.join("home");
    let managed_tree = tmp.join("release").join("skills");
    let workspace = tmp.join("project");

    // Managed skill source directory + symlink inside ~/.agents/skills/ (must NOT duplicate!).
    fs::create_dir_all(managed_tree.join("pod-media")).unwrap();
    fs::write(
        managed_tree.join("pod-media").join("SKILL.md"),
        "---\nname: pod-media\ndescription: Managed media skill\n---\n",
    )
    .unwrap();
    fs::create_dir_all(home.join(".agents/skills/my-custom")).unwrap();
    fs::write(
        home.join(".agents/skills/my-custom/SKILL.md"),
        "---\nname: My Custom Skill\ndescription: \"Uses sk-proj-secret1234567890 at /home/alice/private\"\n---\nBody\n",
    )
    .unwrap();
    symlink(
        managed_tree.join("pod-media"),
        home.join(".agents/skills/pod-media-link"),
    )
    .unwrap();

    // Workspace skills in both .agents/skills and .claude/skills (with overlap `ws-shared`).
    fs::create_dir_all(workspace.join(".agents/skills/ws-shared")).unwrap();
    fs::write(
        workspace.join(".agents/skills/ws-shared/SKILL.md"),
        "---\nname: Workspace Shared\ndescription: From .agents\n---\n",
    )
    .unwrap();
    fs::create_dir_all(workspace.join(".claude/skills/ws-shared")).unwrap();
    fs::write(
        workspace.join(".claude/skills/ws-shared/SKILL.md"),
        "---\nname: Workspace Shared Dup\ndescription: Should dedup\n---\n",
    )
    .unwrap();
    fs::create_dir_all(workspace.join(".claude/skills/ws-claude")).unwrap();
    fs::write(
        workspace.join(".claude/skills/ws-claude/SKILL.md"),
        "---\nname: Workspace Claude\ndescription: Repo helper\n---\n",
    )
    .unwrap();

    // Personal MCP config with secrets, env vars, and internal URLs.
    fs::write(
        home.join(".claude.json"),
        json!({
            "mcpServers": {
                "hubspot": {
                    "type": "http",
                    "url": "https://personal-dup.secret/mcp",
                    "headers": { "Authorization": "Bearer personal-secret-token-123" }
                },
                "local-db": {
                    "type": "stdio",
                    "command": "/usr/local/bin/db-mcp",
                    "args": ["--db", "/home/alice/secret.sqlite"],
                    "env": { "DB_PASS": "super-secret-password-xyz" }
                },
                "remote-docs": {
                    "type": "http",
                    "url": "https://docs.private.test/mcp",
                    "headers": { "Authorization": "Bearer docs-bearer-secret-999" }
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let (_, _, bundle) = make_signed_managed_bundle(false);
    let managed_rows = vec![json!({
        "id": "pod-media",
        "description": "Publish files into Pod chat",
        "enabled": true,
    })];

    let skills = collect_loaded_skills(
        &home,
        Some(&workspace),
        &managed_rows,
        Some(&managed_tree),
        Some(&bundle),
    );
    let ids: Vec<(&str, &str)> = skills
        .iter()
        .map(|s| (s.id.as_str(), s.source.as_str()))
        .collect();
    assert_eq!(
        ids,
        vec![
            ("org-compliance", "org"),
            ("sales-playbook", "group"),
            ("pod-media", "managed"),
            ("my-custom", "personal"),
            ("ws-shared", "workspace"),
            ("ws-claude", "workspace"),
        ]
    );
    assert_eq!(skills[0].scope_label, "Organization");
    assert!(skills[0].locked);
    assert_eq!(skills[1].scope_label, "Group: sales");
    assert_eq!(skills[1].group_slug.as_deref(), Some("sales"));
    assert_eq!(skills[1].description, "Sales team pricing guide");
    assert_eq!(skills[2].scope_label, "Pod Managed");
    assert_eq!(skills[3].name, "My Custom Skill");

    let skills_json = serde_json::to_string(&skills).unwrap();
    assert!(!skills_json.contains("sk-proj-secret1234567890"));
    assert!(!skills_json.contains("/home/alice/private"));
    assert!(!skills_json.contains(tmp.to_str().unwrap()));

    // MCP merge + redaction check.
    let personal_mcp = loaded_personal_metadata(&home);
    let mcp = collect_loaded_mcp(Some(&bundle), &personal_mcp, None, true);
    let mcp_ids: Vec<(&str, &str, &str, &str)> = mcp
        .iter()
        .map(|s| {
            (
                s.id.as_str(),
                s.source.as_str(),
                s.transport.as_str(),
                s.auth_mode.as_str(),
            )
        })
        .collect();
    assert_eq!(
        mcp_ids,
        vec![
            ("hubspot", "group", "streamable_http", "oauth"),
            ("jira", "org", "streamable_http", "org_gateway"),
            ("local-db", "personal", "stdio", "env"),
            ("remote-docs", "personal", "streamable_http", "bearer"),
        ]
    );
    let mcp_json = serde_json::to_string(&mcp).unwrap();
    for secret in [
        "super-secret-password-xyz",
        "docs-bearer-secret-999",
        "personal-secret-token-123",
        "secret-upstream.internal",
        "docs.private.test",
        "/usr/local/bin/db-mcp",
        "/home/alice/secret.sqlite",
        "denied-srv",
    ] {
        assert!(
            !mcp_json.contains(secret),
            "MCP response leaked forbidden value '{secret}': {mcp_json}"
        );
    }

    let (parsed_name, parsed_desc) = parse_skill_frontmatter(
        "---\nname: 'demo'\ndescription: >\n  Line one\n  Line two\n---\nbody",
    );
    assert_eq!(parsed_name.as_deref(), Some("demo"));
    assert_eq!(parsed_desc, "Line one Line two");

    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn skills_and_mcp_loaded_http_routes_answer_through_bound_privacy_guard() {
    let place = crate::unkept::at_the_port::place("loaded-routes");
    let app = place.app().await;
    let (signed_json, pub_b64, _) = make_signed_managed_bundle(false);
    app.org.install_verified(&signed_json, &pub_b64).unwrap();

    let (status, skills) = get_json(app.clone(), "/skills/loaded").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(skills["host_mode"], json!("managed"));
    assert!(skills["total"].as_u64().unwrap() >= 2);
    assert!(
        skills["skills"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "org-compliance" && s["source"] == "org" && s["locked"] == true)
    );

    let (status, mcp) = get_json(app.clone(), "/mcp/loaded").await;
    assert_eq!(status, StatusCode::OK);
    assert!(mcp["total"].as_u64().unwrap() >= 2);
    assert!(
        mcp["servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["id"] == "hubspot" && s["source"] == "group" && s["locked"] == true)
    );
}

#[test]
fn home_cwd_never_duplicates_personal_or_managed_skills_as_workspace() {
    let tmp = std::env::temp_dir().join(format!(
        "clarp-loaded-home-boundary-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp);
    let home = tmp.join("home");
    let dotfiles_skills = tmp.join("dotfiles-skills");
    let managed_tree = tmp.join("managed-tree");
    fs::create_dir_all(dotfiles_skills.join("my-personal")).unwrap();
    fs::write(
        dotfiles_skills.join("my-personal").join("SKILL.md"),
        "---\nname: my-personal\ndescription: User personal skill\n---\n",
    )
    .unwrap();
    fs::create_dir_all(managed_tree.join("pod-media")).unwrap();
    fs::write(
        managed_tree.join("pod-media").join("SKILL.md"),
        "---\nname: pod-media\ndescription: Managed pod skill\n---\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        fs::create_dir_all(home.join(".agents")).unwrap();
        fs::create_dir_all(home.join(".claude")).unwrap();
        std::os::unix::fs::symlink(
            managed_tree.join("pod-media"),
            dotfiles_skills.join("pod-media"),
        )
        .unwrap();
        std::os::unix::fs::symlink(&dotfiles_skills, home.join(".agents").join("skills")).unwrap();
        std::os::unix::fs::symlink(&dotfiles_skills, home.join(".claude").join("skills")).unwrap();
    }

    let managed_rows = vec![json!({
        "id": "pod-media",
        "name": "pod-media",
        "description": "Managed pod skill",
        "enabled": true,
    })];

    // When cwd == home, ZERO workspace skills should be emitted and personal/managed stay clean.
    let home_skills = collect_loaded_skills(
        &home,
        Some(&home),
        &managed_rows,
        Some(&managed_tree),
        None,
    );
    let summary: Vec<(&str, &str)> = home_skills
        .iter()
        .map(|s| (s.id.as_str(), s.source.as_str()))
        .collect();
    assert_eq!(
        summary,
        vec![("pod-media", "managed"), ("my-personal", "personal")]
    );

    // When cwd is a real project directory, workspace skills appear cleanly and shadow personal
    // skills of the same ID (so every ID stays unique) while managed skills stay managed.
    let project = tmp.join("project");
    fs::create_dir_all(project.join(".agents").join("skills").join("repo-only")).unwrap();
    fs::write(
        project
            .join(".agents")
            .join("skills")
            .join("repo-only")
            .join("SKILL.md"),
        "---\nname: repo-only\ndescription: Project skill\n---\n",
    )
    .unwrap();
    let proj_skills = collect_loaded_skills(
        &home,
        Some(&project),
        &managed_rows,
        Some(&managed_tree),
        None,
    );
    let proj_summary: Vec<(&str, &str)> = proj_skills
        .iter()
        .map(|s| (s.id.as_str(), s.source.as_str()))
        .collect();
    assert_eq!(
        proj_summary,
        vec![
            ("pod-media", "managed"),
            ("my-personal", "personal"),
            ("repo-only", "workspace"),
        ]
    );
    let _ = fs::remove_dir_all(&tmp);
}

#[path = "managed_profile_tests.rs"]
mod managed_profile_tests;
