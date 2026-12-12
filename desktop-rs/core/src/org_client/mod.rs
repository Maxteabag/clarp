//! Wire protocol types, Settings persistence, request builders, response parsers,
//! deep-link parsing, and DLP redaction summaries for `pod-org-host` (`contract/org/SPEC.md`).
//!
//! Pure and network-free so `clarp-core` stays testable without an HTTP runtime;
//! `clarp_net::org::OrgHttpClient` executes these requests and streams room events.


mod enterprise;
mod http;
mod http_rooms;
mod models;
mod parse;
#[cfg(test)]
mod tests;

pub use enterprise::*;
pub use http::OrgApiBuilder;
pub use models::*;
pub use parse::*;

use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

use crate::json::string;
use crate::settings::Settings;

// ---- Settings persistence keys

pub const ORG_BASE_URL_KEY: &str = "org/baseUrl";
pub const ORG_ACCESS_TOKEN_KEY: &str = "org/accessToken";
pub const ORG_REFRESH_TOKEN_KEY: &str = "org/refreshToken";
pub const ORG_NAME_KEY: &str = "org/orgName";
pub const ORG_ID_KEY: &str = "org/orgId";
pub const ORG_USER_ID_KEY: &str = "org/userId";
pub const ORG_ROLE_KEY: &str = "org/role";
pub const ORG_DEVICE_ID_KEY: &str = "org/deviceId";
pub const ORG_SCIM_TOKEN_KEY: &str = "org/scimToken";

pub const DEFAULT_ORG_BASE_URL: &str = "http://127.0.0.1:7690";

/// Persisted connection & session state for `pod-org-host`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgConfig {
    pub base_url: String,
    pub access_token: String,
    pub refresh_token: String,
    pub org_name: String,
    pub org_id: String,
    pub user_id: String,
    pub role: String,
    pub device_id: String,
    pub scim_token: String,
}

impl OrgConfig {
    pub fn load(settings: &Settings) -> Self {
        Self {
            base_url: settings.string(ORG_BASE_URL_KEY, ""),
            access_token: settings.string(ORG_ACCESS_TOKEN_KEY, ""),
            refresh_token: settings.string(ORG_REFRESH_TOKEN_KEY, ""),
            org_name: settings.string(ORG_NAME_KEY, ""),
            org_id: settings.string(ORG_ID_KEY, ""),
            user_id: settings.string(ORG_USER_ID_KEY, ""),
            role: settings.string(ORG_ROLE_KEY, ""),
            device_id: settings.string(ORG_DEVICE_ID_KEY, ""),
            scim_token: settings.string(ORG_SCIM_TOKEN_KEY, ""),
        }
    }

    pub fn save(&self, settings: &mut Settings) {
        let base = normalize_org_base_url(&self.base_url);
        settings.set(ORG_BASE_URL_KEY, base);
        // Never persist bearer, refresh, or SCIM secrets in plaintext settings.json;
        // remove any legacy plaintext entries on save.
        settings.remove(ORG_ACCESS_TOKEN_KEY);
        settings.remove(ORG_REFRESH_TOKEN_KEY);
        settings.remove(ORG_SCIM_TOKEN_KEY);
        settings.set(ORG_NAME_KEY, self.org_name.clone());
        settings.set(ORG_ID_KEY, self.org_id.clone());
        settings.set(ORG_USER_ID_KEY, self.user_id.clone());
        settings.set(ORG_ROLE_KEY, self.role.clone());
        if !self.device_id.is_empty() {
            settings.set(ORG_DEVICE_ID_KEY, self.device_id.clone());
        } else {
            settings.remove(ORG_DEVICE_ID_KEY);
        }
    }

    pub fn clear_auth(&mut self, settings: &mut Settings) {
        self.access_token.clear();
        self.refresh_token.clear();
        self.scim_token.clear();
        self.user_id.clear();
        self.role.clear();
        self.device_id.clear();
        settings.remove(ORG_ACCESS_TOKEN_KEY);
        settings.remove(ORG_REFRESH_TOKEN_KEY);
        settings.remove(ORG_SCIM_TOKEN_KEY);
        settings.remove(ORG_USER_ID_KEY);
        settings.remove(ORG_ROLE_KEY);
        settings.remove(ORG_DEVICE_ID_KEY);
    }

    /// Switches `base_url` to `new_url` when different, clearing all active
    /// authentication and SCIM tokens so credentials can never leak to another server.
    pub fn switch_base_url(&mut self, new_url: &str, settings: &mut Settings) -> bool {
        let norm = normalize_org_base_url(new_url);
        if norm.is_empty() || normalize_org_base_url(&self.base_url) == norm {
            return false;
        }
        self.clear_auth(settings);
        self.org_name.clear();
        self.org_id.clear();
        self.base_url = norm;
        self.save(settings);
        true
    }

    /// Returns whether this config has any secret tokens loaded in memory.
    pub fn has_secrets(&self) -> bool {
        !self.access_token.is_empty() || !self.refresh_token.is_empty() || !self.scim_token.is_empty()
    }

    /// Encodes in-memory org secrets as a JSON payload for the OS credential store.
    pub fn encode_secrets(&self) -> String {
        serde_json::json!({
            "access_token": self.access_token,
            "refresh_token": self.refresh_token,
            "scim_token": self.scim_token,
        })
        .to_string()
    }

    /// Hydrates in-memory org secrets from a JSON payload retrieved from the OS credential store.
    pub fn apply_secrets_json(&mut self, raw: &str) -> bool {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) else {
            return false;
        };
        self.access_token = string(&obj, "access_token");
        self.refresh_token = string(&obj, "refresh_token");
        self.scim_token = string(&obj, "scim_token");
        true
    }

    pub fn effective_base_url(&self) -> String {
        let trimmed = normalize_org_base_url(&self.base_url);
        if trimmed.is_empty() {
            DEFAULT_ORG_BASE_URL.to_owned()
        } else {
            trimmed
        }
    }

    pub fn has_session(&self) -> bool {
        !self.access_token.trim().is_empty()
    }

    pub fn is_org_admin(&self) -> bool {
        matches!(self.role.as_str(), "org_owner" | "org_admin")
    }

    pub fn is_org_owner(&self) -> bool {
        self.role == "org_owner"
    }
}

/// Trims whitespace and trailing slashes from an org server URL.
pub fn normalize_org_base_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_owned()
}

/// Credential-store key bound to a specific normalized organization server URL.
pub fn org_credential_key(base_url: &str) -> String {
    let norm = normalize_org_base_url(base_url);
    let base = if norm.is_empty() { DEFAULT_ORG_BASE_URL } else { &norm };
    format!("org-session:{base}")
}

/// Computes lowercase hex SHA-256 of `bytes` (used for versioned skills).
pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ---- Deep-link parser (`pod://org-join?...`)

/// Parsed result of either a raw invite code or a `pod://org-join?...` deep link.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgJoinLink {
    pub code: String,
    pub org_id: Option<String>,
    pub server_url: Option<String>,
}

/// Accept both mobile schemes and raw codes. A link that supplies an invalid
/// server must never fall through to redemption against the current server.
pub fn parse_org_join_link(input: &str) -> OrgJoinLink {
    let trimmed = input.trim();
    match Url::parse(trimmed) {
        Ok(link) => parse_invite(&link).unwrap_or_default(),
        Err(url::ParseError::RelativeUrlWithoutBase) if !trimmed.contains("://") => OrgJoinLink {
            code: trimmed.to_owned(),
            ..Default::default()
        },
        _ => OrgJoinLink::default(),
    }
}

fn is_org_route(link: &Url, route: &str) -> bool {
    let path = link.path().trim_matches('/');
    let matches = match link.host_str() {
        Some(host) => host.eq_ignore_ascii_case(route) && path.is_empty(),
        None => path.eq_ignore_ascii_case(route),
    };
    matches!(link.scheme(), "pod" | "clarp")
        && matches
        && link.port().is_none()
        && link.username().is_empty()
        && link.password().is_none()
        && link.fragment().is_none()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgSignInTarget {
    pub base_url: String,
    pub add_host: bool,
}

/// A typed domain follows the button the member chose. A pasted sign-in
/// link carries the same explicit Host choice as its mobile counterpart.
pub fn sign_in_target(raw: &str, add_host: bool) -> Option<OrgSignInTarget> {
    if let Ok(link) = Url::parse(raw.trim())
        && matches!(link.scheme(), "pod" | "clarp")
    {
        if !is_org_route(&link, "org-sso") {
            return None;
        }
        let (mut address, mut mode) = (None, None);
        for (key, value) in link.query_pairs() {
            match key.to_ascii_lowercase().as_str() {
                "url" | "org_url" | "server" | "base_url" | "baseurl" => {
                    if address.replace(normalize_org_domain_or_url(&value)).is_some() {
                        return None;
                    }
                }
                "managed" if mode.is_none() => {
                    mode = Some(match value.trim().to_ascii_lowercase().as_str() {
                        "1" | "true" | "yes" => true,
                        "0" | "false" | "no" => false,
                        _ => return None,
                    });
                }
                "managed" => return None,
                _ => {}
            }
        }
        return Some(OrgSignInTarget {
            base_url: address.filter(|s| !s.is_empty())?,
            add_host: mode.unwrap_or(true),
        });
    }
    let base_url = normalize_org_domain_or_url(raw);
    (!base_url.is_empty()).then_some(OrgSignInTarget { base_url, add_host })
}

fn parse_invite(link: &Url) -> Option<OrgJoinLink> {
    if !is_org_route(link, "org-join") {
        return None;
    }
    let (mut code, mut org_id, mut server_url) = (None, None, None);
    for (key, value) in link.query_pairs() {
        let value = value.trim();
        let previous = match key.to_ascii_lowercase().as_str() {
            "code" | "invite" | "invite_code" => code.replace(value.to_owned()),
            "org_id" | "org" => org_id.replace(value.to_owned()),
            "url" | "org_url" | "server" | "base_url" | "baseurl" => {
                let url = normalize_org_domain_or_url(value);
                if url.is_empty() || !value.contains("://") {
                    return None;
                }
                server_url.replace(url)
            }
            _ => continue,
        };
        if previous.is_some() {
            return None;
        }
    }
    Some(OrgJoinLink { code: code.filter(|c| !c.is_empty())?, org_id, server_url })
}

impl OrgInviteCreated {
    /// The service may be behind a reverse proxy and issues a code without
    /// a public address. Include the address the administrator signed in to
    /// unless this invitation already has one.
    pub fn url_for_sharing(&self, address: &str) -> String {
        let Ok(mut url) = Url::parse(&self.join_url) else { return self.join_url.clone() };
        let Some(invite) = parse_invite(&url) else { return self.join_url.clone() };
        let base = normalize_org_domain_or_url(address);
        if invite.code != self.code || invite.server_url.is_some() || base.is_empty() {
            return self.join_url.clone();
        }
        url.query_pairs_mut().append_pair("url", &base);
        url.into()
    }
}

/// Formats a human-readable DLP scrubber summary after graduating a local agent.
pub fn format_dlp_redaction_summary(redactions_count: usize, redacted_fields: &[String]) -> String {
    if redactions_count == 0 {
        return "DLP scrubber: 0 secrets or local paths detected (clean handoff).".to_owned();
    }
    let noun = if redactions_count == 1 {
        "item"
    } else {
        "items"
    };
    if redacted_fields.is_empty() {
        format!("DLP scrubber redacted {redactions_count} sensitive {noun}.")
    } else {
        format!(
            "DLP scrubber redacted {redactions_count} sensitive {noun} in: {}.",
            redacted_fields.join(", ")
        )
    }
}

/// Formats a server error body into a clean human-readable message.
pub fn format_api_error(status: u16, body: &str) -> String {
    if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(body) {
        let msg = string(&obj, "message");
        let code = string(&obj, "error");
        if !msg.is_empty() && !code.is_empty() {
            return format!("{msg} ({code})");
        }
        if !msg.is_empty() {
            return msg;
        }
        if !code.is_empty() {
            return format!("Request rejected ({code}, code {status})");
        }
    }
    let snippet = body.trim();
    if snippet.is_empty() {
        format!("Server returned error code {status}")
    } else if snippet.chars().count() > 160 {
        let truncated: String = snippet.chars().take(160).collect();
        format!("Server error ({status}): {truncated}...")
    } else {
        format!("Server error ({status}): {snippet}")
    }
}
