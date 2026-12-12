//! The owner edits a redacted projection of the provider settings. Saving
//! group mappings must preserve the confidential client's existing credential.
use axum::{extract::State, Json};
use org_core::{
    get_meta_conn, record_audit, set_meta_conn, validate_outbound_url, ApiError, AppState,
    Principal, Role,
};
use rusqlite::Connection;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;

const REDACTED: &str = "[REDACTED]";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OidcConfig {
    pub enabled: bool,
    pub issuer_url: String,
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    pub jwks_uri: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default = "default_group_claim")]
    pub group_claim: String,
    #[serde(default)]
    pub group_role_map: HashMap<String, String>,
}

fn default_group_claim() -> String {
    "groups".to_string()
}

fn read_config(conn: &Connection) -> Result<Option<OidcConfig>, ApiError> {
    let Some(raw) = get_meta_conn(conn, "oidc_config")? else {
        return Ok(None);
    };
    Ok(Some(serde_json::from_str(&raw)?))
}

pub(super) fn load_oidc_config(state: &AppState) -> Result<Option<OidcConfig>, ApiError> {
    state.db.with_conn(read_config)
}

#[derive(Default)]
enum SecretEdit {
    #[default]
    Keep,
    Clear,
    Replace(String),
}

impl<'de> Deserialize<'de> for SecretEdit {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match Option::<String>::deserialize(deserializer)? {
            Some(value) if value == REDACTED => Self::Keep,
            Some(value) if !value.is_empty() => Self::Replace(value),
            _ => Self::Clear,
        })
    }
}

#[derive(Deserialize)]
pub(super) struct Update {
    #[serde(default)]
    client_secret: SecretEdit,
    #[serde(flatten)]
    config: OidcConfig,
}

impl SecretEdit {
    fn resolve(self, conn: &Connection, next: &OidcConfig) -> Result<Option<String>, ApiError> {
        match self {
            Self::Replace(secret) => Ok(Some(secret)),
            Self::Clear => Ok(None),
            Self::Keep => Ok(read_config(conn)?
                .filter(|prior| {
                    prior.issuer_url == next.issuer_url
                        && prior.client_id == next.client_id
                        && prior.token_endpoint == next.token_endpoint
                })
                .and_then(|prior| prior.client_secret)
                .filter(|secret| !secret.is_empty() && secret != REDACTED)),
        }
    }
}

pub(super) async fn put_oidc_config(
    State(state): State<AppState>,
    principal: Principal,
    Json(update): Json<Update>,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_org_owner() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner can configure OIDC",
        ));
    }
    let mut cfg = update.config;
    for (group_name, role_str) in &cfg.group_role_map {
        let Some(mapped) = Role::from_str_role(role_str) else {
            return Err(ApiError::bad_request(
                "invalid_role",
                format!("unsupported role '{role_str}' for group '{group_name}'"),
            ));
        };
        if mapped == Role::OrgOwner {
            return Err(ApiError::bad_request(
                "forbidden_role_mapping",
                "group_role_map cannot grant org_owner",
            ));
        }
    }
    if cfg.enabled || !cfg.token_endpoint.trim().is_empty() {
        validate_outbound_url(&cfg.token_endpoint, state.allow_loopback_outbound)?;
    }
    if cfg.enabled || !cfg.jwks_uri.trim().is_empty() {
        validate_outbound_url(&cfg.jwks_uri, state.allow_loopback_outbound)?;
    }
    if cfg.enabled || !cfg.authorization_endpoint.trim().is_empty() {
        validate_outbound_url(&cfg.authorization_endpoint, state.allow_loopback_outbound)?;
    }
    if cfg.enabled || !cfg.issuer_url.trim().is_empty() {
        validate_outbound_url(&cfg.issuer_url, state.allow_loopback_outbound)?;
    }
    state.db.with_active_account(&principal, |conn| {
        // Read the current credential under the same transaction as the
        // replacement. A failed audit append must roll back the edit too.
        let tx = conn.unchecked_transaction()?;
        cfg.client_secret = update.client_secret.resolve(&tx, &cfg)?;
        let raw = serde_json::to_string(&cfg)?;
        set_meta_conn(&tx, "oidc_config", &raw)?;
        record_audit(
            &tx,
            Some(&principal.user_id),
            "oidc.config_update",
            "oidc",
            "success",
            &json!({"enabled": cfg.enabled, "issuer_url": cfg.issuer_url, "client_id": cfg.client_id}),
        )?;
        tx.commit()?;
        Ok(())
    })?;
    Ok(Json(json!({"ok": true})))
}

pub(super) async fn get_oidc_config(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    if !principal.is_org_admin() {
        return Err(ApiError::forbidden(
            "forbidden",
            "only org_owner or org_admin can read OIDC config",
        ));
    }
    let Some(mut cfg) = load_oidc_config(&state)? else {
        return Ok(Json(json!({"enabled": false})));
    };
    if cfg.client_secret.is_some() {
        cfg.client_secret = Some(REDACTED.to_owned());
    }
    Ok(Json(serde_json::to_value(cfg)?))
}
