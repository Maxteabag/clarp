//! Enterprise wire models, request builders, and parsers for `pod-org-host`:
//! - Org Discovery (`GET /.well-known/pod-org.json`)
//! - User Managed Host provisioning (`POST /v1/me/host`)
//! - Managed Hosts admin registry (`GET/POST/DELETE /v1/managed-hosts`)
//! - Org & Group Model Routing (`GET/PUT /v1/routing/org`, `/v1/groups/{slug}/routing`)
//! - Org & Group Skills CRUD (`GET/POST/PUT/DELETE /v1/skills`)
//! - Org & Group MCP Servers CRUD (`GET/POST/PUT/DELETE /v1/mcp/servers`)

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::host_mode::{HostMode, RoutingProfile, parse_routing_profiles};
use crate::json::{Object, array, boolean, integer, string};

use super::http::{OrgApiBuilder, encode_segment};
use super::{OrgApiRequest, OrgRegisterMcpServer, sha256_hex};

// ---- Wire models

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgDiscovery {
    pub schema: String,
    pub org_id: String,
    pub org_name: String,
    pub org_public_key: String,
    pub managed_mode: bool,
    pub oidc_enabled: bool,
    pub oidc_start_url: String,
    pub provision_url: String,
    pub bundle_url: String,
    pub routing_profiles: Vec<RoutingProfile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProvisionedManagedHost {
    pub host_url: String,
    pub host_mode: HostMode,
    pub host_name: String,
    pub org_id: String,
    pub org_name: String,
    pub session_token: String,
    pub bundle_url: String,
    pub org_public_key: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgManagedHost {
    pub id: String,
    pub org_id: String,
    pub user_id: Option<String>,
    pub group_slug: Option<String>,
    pub host_name: String,
    pub host_url: String,
    pub host_mode: HostMode,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgCreateManagedHost {
    pub user_id: Option<String>,
    pub group_slug: Option<String>,
    pub host_name: String,
    pub host_url: String,
    pub host_token: Option<String>,
    pub host_mode: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgRoutingPolicy {
    pub managed_mode: bool,
    pub gateway_url: String,
    pub allow_raw_models: bool,
    pub dlp_fallback_profile: Option<String>,
    pub profiles: Vec<RoutingProfile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgUpsertSkill {
    pub id: Option<String>,
    pub name: String,
    pub description: String,
    pub version: String,
    pub scope: String,
    pub policy: String,
    pub enabled: bool,
    pub content: String,
}

/// Computes an RFC 7636 PKCE S256 code challenge (`BASE64URL-NOPAD(SHA256(verifier))`).
pub fn pkce_s256_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64url_no_pad(&digest)
}

fn base64url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        }
    }
    out
}

/// Accepts a bare domain (`acme.com`, `org.acme.com`) or full URL
/// (`https://org.acme.com`, `http://127.0.0.1:7690`) and returns a normalized
/// base URL ready for `/.well-known/pod-org.json` discovery.
pub fn normalize_org_domain_or_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let explicit = trimmed.contains("://");
    let address = if explicit { trimmed.to_owned() } else { format!("https://{trimmed}") };
    let Ok(url) = url::Url::parse(&address) else {
        return String::new();
    };
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return String::new();
    }
    let loopback = match url.host() {
        Some(url::Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    if loopback && !explicit {
        format!("http://{trimmed}")
    } else {
        address
    }
}

// ---- Request builders

impl OrgApiBuilder {
    pub fn discover_org(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/.well-known/pod-org.json"),
            headers: Vec::new(),
            body: None,
        }
    }

    pub fn provision_my_host(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/me/host"),
            headers: self.bearer_headers(None),
            body: Some(json!({})),
        }
    }

    pub fn list_skills_scoped(&self, scope: Option<&str>) -> OrgApiRequest {
        let params = scope
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all")
            .map(|s| vec![("scope", s.to_owned())])
            .unwrap_or_default();
        OrgApiRequest {
            method: "GET",
            url: self.endpoint_with_query("/v1/skills", &params),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn upsert_skill(&self, req: &OrgUpsertSkill) -> OrgApiRequest {
        let digest = sha256_hex(req.content.as_bytes());
        let policy = if req.policy.trim().is_empty() {
            "approved"
        } else {
            req.policy.trim()
        };
        let scope = if req.scope.trim().is_empty() {
            "org"
        } else {
            req.scope.trim()
        };
        let body = json!({
            "name": req.name.trim(),
            "description": req.description.trim(),
            "version": req.version.trim(),
            "scope": scope,
            "policy": policy,
            "enabled": req.enabled,
            "content": req.content,
            "sha256": digest,
        });
        if let Some(id) = req.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            OrgApiRequest {
                method: "PUT",
                url: self.endpoint(&format!("/v1/skills/{}", encode_segment(id))),
                headers: self.bearer_headers(None),
                body: Some(body),
            }
        } else {
            OrgApiRequest {
                method: "POST",
                url: self.endpoint("/v1/skills"),
                headers: self.bearer_headers(None),
                body: Some(body),
            }
        }
    }

    pub fn delete_skill(&self, id: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "DELETE",
            url: self.endpoint(&format!("/v1/skills/{}", encode_segment(id))),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn list_mcp_servers_scoped(&self, scope: Option<&str>) -> OrgApiRequest {
        let params = scope
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "all")
            .map(|s| vec![("scope", s.to_owned())])
            .unwrap_or_default();
        OrgApiRequest {
            method: "GET",
            url: self.endpoint_with_query("/v1/mcp/servers", &params),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn update_mcp_server(&self, id: &str, server: &OrgRegisterMcpServer) -> OrgApiRequest {
        let mut req = self.register_mcp_server(server);
        req.method = "PUT";
        req.url = self.endpoint(&format!("/v1/mcp/servers/{}", encode_segment(id)));
        req
    }

    pub fn delete_mcp_server(&self, id: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "DELETE",
            url: self.endpoint(&format!("/v1/mcp/servers/{}", encode_segment(id))),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn get_org_routing(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/routing/org"),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn set_org_routing(&self, policy: &OrgRoutingPolicy) -> OrgApiRequest {
        OrgApiRequest {
            method: "PUT",
            url: self.endpoint("/v1/routing/org"),
            headers: self.bearer_headers(None),
            body: Some(routing_policy_to_json(policy)),
        }
    }

    pub fn get_group_routing(&self, slug: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint(&format!("/v1/groups/{}/routing", encode_segment(slug))),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn set_group_routing(&self, slug: &str, policy: &OrgRoutingPolicy) -> OrgApiRequest {
        OrgApiRequest {
            method: "PUT",
            url: self.endpoint(&format!("/v1/groups/{}/routing", encode_segment(slug))),
            headers: self.bearer_headers(None),
            body: Some(routing_policy_to_json(policy)),
        }
    }

    pub fn list_managed_hosts(&self) -> OrgApiRequest {
        OrgApiRequest {
            method: "GET",
            url: self.endpoint("/v1/managed-hosts"),
            headers: self.bearer_headers(None),
            body: None,
        }
    }

    pub fn create_managed_host(&self, req: &OrgCreateManagedHost) -> OrgApiRequest {
        let mut body = Map::new();
        body.insert("host_name".into(), json!(req.host_name.trim()));
        body.insert("host_url".into(), json!(req.host_url.trim()));
        let mode = if req.host_mode.trim().is_empty() {
            "managed"
        } else {
            req.host_mode.trim()
        };
        body.insert("host_mode".into(), json!(mode));
        if let Some(uid) = req.user_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("user_id".into(), json!(uid));
        }
        if let Some(g) = req.group_slug.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("group_slug".into(), json!(g));
        }
        if let Some(tok) = req.host_token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            body.insert("host_token".into(), json!(tok));
        }
        OrgApiRequest {
            method: "POST",
            url: self.endpoint("/v1/managed-hosts"),
            headers: self.bearer_headers(None),
            body: Some(Value::Object(body)),
        }
    }

    pub fn delete_managed_host(&self, id: &str) -> OrgApiRequest {
        OrgApiRequest {
            method: "DELETE",
            url: self.endpoint(&format!("/v1/managed-hosts/{}", encode_segment(id))),
            headers: self.bearer_headers(None),
            body: None,
        }
    }
}

fn routing_policy_to_json(policy: &OrgRoutingPolicy) -> Value {
    let mut body = Map::new();
    body.insert("managed_mode".into(), json!(policy.managed_mode));
    body.insert("gateway_url".into(), json!(policy.gateway_url.trim()));
    body.insert("allow_raw_models".into(), json!(policy.allow_raw_models));
    if let Some(fb) = policy
        .dlp_fallback_profile
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        body.insert("dlp_fallback_profile".into(), json!(fb));
    } else {
        body.insert("dlp_fallback_profile".into(), Value::Null);
    }
    let profiles: Vec<Value> = policy.profiles.iter().map(RoutingProfile::to_json).collect();
    body.insert("profiles".into(), Value::Array(profiles));
    Value::Object(body)
}

// ---- Response parsers

fn opt_string(obj: &Object, key: &str) -> Option<String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn parse_org_discovery(obj: &Object) -> OrgDiscovery {
    let oidc_start_url = string(obj, "oidc_start_url");
    let provision_url = string(obj, "provision_url");
    let bundle_url = string(obj, "bundle_url");
    OrgDiscovery {
        schema: string(obj, "schema"),
        org_id: string(obj, "org_id"),
        org_name: string(obj, "org_name"),
        org_public_key: string(obj, "org_public_key"),
        managed_mode: boolean(obj, "managed_mode"),
        oidc_enabled: boolean(obj, "oidc_enabled"),
        oidc_start_url: if oidc_start_url.is_empty() {
            "/v1/auth/oidc/start".to_owned()
        } else {
            oidc_start_url
        },
        provision_url: if provision_url.is_empty() {
            "/v1/me/host".to_owned()
        } else {
            provision_url
        },
        bundle_url: if bundle_url.is_empty() {
            "/v1/bundle".to_owned()
        } else {
            bundle_url
        },
        routing_profiles: parse_routing_profiles(&array(obj, "routing_profiles")),
    }
}

pub fn parse_provisioned_managed_host(obj: &Object) -> ProvisionedManagedHost {
    let mode_raw = string(obj, "host_mode");
    ProvisionedManagedHost {
        host_url: string(obj, "host_url"),
        host_mode: if mode_raw.is_empty() {
            HostMode::Managed
        } else {
            HostMode::from_str_lenient(&mode_raw)
        },
        host_name: string(obj, "host_name"),
        org_id: string(obj, "org_id"),
        org_name: string(obj, "org_name"),
        session_token: string(obj, "session_token"),
        bundle_url: string(obj, "bundle_url"),
        org_public_key: string(obj, "org_public_key"),
    }
}

pub fn parse_managed_host(obj: &Object) -> OrgManagedHost {
    let mode_raw = string(obj, "host_mode");
    OrgManagedHost {
        id: string(obj, "id"),
        org_id: string(obj, "org_id"),
        user_id: opt_string(obj, "user_id"),
        group_slug: opt_string(obj, "group_slug"),
        host_name: string(obj, "host_name"),
        host_url: string(obj, "host_url"),
        host_mode: if mode_raw.is_empty() {
            HostMode::Managed
        } else {
            HostMode::from_str_lenient(&mode_raw)
        },
        created_at_ms: integer(obj, "created_at_ms"),
        updated_at_ms: integer(obj, "updated_at_ms"),
    }
}

pub fn parse_managed_hosts_list(obj: &Object) -> Vec<OrgManagedHost> {
    let key = if obj.contains_key("managed_hosts") {
        "managed_hosts"
    } else {
        "hosts"
    };
    array(obj, key)
        .into_iter()
        .filter_map(|v| v.as_object().map(parse_managed_host))
        .collect()
}

pub fn parse_routing_policy(obj: &Object) -> OrgRoutingPolicy {
    let target = obj
        .get("routing")
        .and_then(Value::as_object)
        .unwrap_or(obj);
    OrgRoutingPolicy {
        managed_mode: boolean(target, "managed_mode"),
        gateway_url: string(target, "gateway_url"),
        allow_raw_models: boolean(target, "allow_raw_models"),
        dlp_fallback_profile: opt_string(target, "dlp_fallback_profile"),
        profiles: parse_routing_profiles(&array(target, "profiles")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_domain_or_url() {
        assert_eq!(normalize_org_domain_or_url("acme.com"), "https://acme.com");
        assert_eq!(normalize_org_domain_or_url("https://org.acme.com/"), "https://org.acme.com");
        assert_eq!(normalize_org_domain_or_url("127.0.0.1:7690"), "http://127.0.0.1:7690");
        assert_eq!(normalize_org_domain_or_url("  "), "");
        for name in ["localhost.example.org", "127.0.0.1.example.org", "localhosting.org"] {
            assert_eq!(normalize_org_domain_or_url(name), format!("https://{name}"));
        }
        assert_eq!(normalize_org_domain_or_url("[::1]:8787"), "http://[::1]:8787");
        assert_eq!(normalize_org_domain_or_url("https://org.example.org/team/"), "https://org.example.org/team");
        assert_eq!(normalize_org_domain_or_url("https://user@org.example.org"), "");
        assert_eq!(normalize_org_domain_or_url("https://org.example.org?x"), "");
        assert_eq!(normalize_org_domain_or_url("other://org.example.org"), "");
    }

    #[test]
    fn pkce_s256_matches_rfc7636_vector() {
        assert_eq!(
            pkce_s256_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn builds_and_parses_enterprise_discovery_and_provisioning() {
        let api = OrgApiBuilder::new("https://org.acme.com", "tok_123");
        let disc_req = api.discover_org();
        assert_eq!(disc_req.method, "GET");
        assert_eq!(disc_req.url, "https://org.acme.com/.well-known/pod-org.json");
        assert!(disc_req.headers.is_empty());

        let prov_req = api.provision_my_host();
        assert_eq!(prov_req.method, "POST");
        assert_eq!(prov_req.url, "https://org.acme.com/v1/me/host");
        assert_eq!(prov_req.headers[0].1, "Bearer tok_123");

        let disc_json = json!({
            "schema": "pod.org-discovery/1",
            "org_id": "org_1",
            "org_name": "Acme Corp",
            "org_public_key": "pub_abc",
            "managed_mode": true,
            "oidc_enabled": true,
            "routing_profiles": [
                { "id": "pod-fast", "label": "Fast", "description": "Speed", "default": true, "local_only": false }
            ]
        })
        .as_object()
        .cloned()
        .unwrap();
        let disc = parse_org_discovery(&disc_json);
        assert_eq!(disc.org_name, "Acme Corp");
        assert!(disc.managed_mode);
        assert!(disc.oidc_enabled);
        assert_eq!(disc.routing_profiles.len(), 1);

        let prov_json = json!({
            "host_url": "https://host-01.acme.com",
            "host_mode": "managed",
            "host_name": "Acme EU Host",
            "org_id": "org_1",
            "org_name": "Acme Corp",
            "session_token": "cld_managed_tok"
        })
        .as_object()
        .cloned()
        .unwrap();
        let prov = parse_provisioned_managed_host(&prov_json);
        assert_eq!(prov.host_mode, HostMode::Managed);
        assert_eq!(prov.host_url, "https://host-01.acme.com");
        assert_eq!(prov.session_token, "cld_managed_tok");
    }

    #[test]
    fn builds_skills_mcp_routing_and_managed_hosts_requests() {
        let api = OrgApiBuilder::new("https://org.acme.com", "admin_tok");
        let create_sk = api.upsert_skill(&OrgUpsertSkill {
            id: None,
            name: "rfp-helper".into(),
            description: "Help with RFPs".into(),
            version: "1.0.0".into(),
            scope: "group:sales".into(),
            policy: "required".into(),
            enabled: true,
            content: "# RFP".into(),
        });
        assert_eq!(create_sk.method, "POST");
        assert_eq!(create_sk.url, "https://org.acme.com/v1/skills");

        let update_sk = api.upsert_skill(&OrgUpsertSkill {
            id: Some("sk_42".into()),
            name: "rfp-helper".into(),
            description: "Updated".into(),
            version: "1.1.0".into(),
            scope: "org".into(),
            policy: "approved".into(),
            enabled: true,
            content: "# RFP v2".into(),
        });
        assert_eq!(update_sk.method, "PUT");
        assert_eq!(update_sk.url, "https://org.acme.com/v1/skills/sk_42");
        assert_eq!(api.delete_skill("sk_42").method, "DELETE");

        let routing_req = api.set_group_routing("sales", &OrgRoutingPolicy {
            managed_mode: true,
            gateway_url: "https://gateway.acme.test/v1".into(),
            allow_raw_models: false,
            dlp_fallback_profile: Some("pod-private".into()),
            profiles: vec![RoutingProfile {
                id: "pod-private".into(),
                label: "Private (Local)".into(),
                description: "On-prem vLLM".into(),
                default: false,
                local_only: true,
                upstream_model: Some("vllm/qwen".into()),
            }],
        });
        assert_eq!(routing_req.method, "PUT");
        assert_eq!(routing_req.url, "https://org.acme.com/v1/groups/sales/routing");

        let mh_req = api.create_managed_host(&OrgCreateManagedHost {
            user_id: Some("usr_1".into()),
            group_slug: None,
            host_name: "Alice Host".into(),
            host_url: "https://alice.acme.com".into(),
            host_token: None,
            host_mode: "managed".into(),
        });
        assert_eq!(mh_req.method, "POST");
        assert_eq!(mh_req.url, "https://org.acme.com/v1/managed-hosts");
        assert_eq!(api.delete_managed_host("mh_9").url, "https://org.acme.com/v1/managed-hosts/mh_9");
    }
}
