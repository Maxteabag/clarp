//! Pure candidate selection, identity validation, independent usability verification, and
//! strict `clarp.claude-login-repair/1` receipt parsing for saved Claude profile auth repair.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;

pub const MAX_PROFILES: usize = 32;
pub const OUTPUT_BYTES: usize = 4096;
pub const REPAIR_SCHEMA: &str = "clarp.claude-login-repair/1";
const FRESH_READ_WINDOW_MS: i64 = 60_000;

static ALIAS_RE: LazyLock<Regex> = LazyLock::new(|| compile(r"^[a-z0-9][a-z0-9_.-]{0,127}$"));
static ORG_UUID_RE: LazyLock<Regex> =
    LazyLock::new(|| compile(r"^[0-9a-fA-F]{8}(?:-[0-9a-fA-F]{4}){3}-[0-9a-fA-F]{12}$"));

fn compile(source: &str) -> Regex {
    #[allow(clippy::expect_used)]
    Regex::new(source).expect("static repair validation regex compiles")
}

/// Why an inactive saved Claude profile was admitted as a repair candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RepairReason {
    AuthError,
    ProviderAuthError,
    SigninOverdue,
    SigninDueSoon,
}

impl RepairReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AuthError => "auth_error",
            Self::ProviderAuthError => "provider_auth_error",
            Self::SigninOverdue => "signin_overdue",
            Self::SigninDueSoon => "signin_due_soon",
        }
    }
}

/// Exact saved inactive profile candidate. Private identity fields are redacted in `Debug`.
#[derive(Clone, PartialEq)]
pub struct RepairProfile {
    pub alias: String,
    pub email: String,
    pub org_uuid: String,
    pub reason: RepairReason,
    pub signin_days_left: Option<f64>,
}

impl fmt::Debug for RepairProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RepairProfile")
            .field("alias", &self.alias)
            .field("reason", &self.reason)
            .field("email", &"[redacted]")
            .field("org_uuid", &"[redacted]")
            .finish()
    }
}

/// Validated inactive saved profile identity (independent of whether it currently needs repair).
#[derive(Clone, PartialEq, Eq)]
pub struct SavedProfile {
    pub alias: String,
    pub email: String,
    pub org_uuid: String,
}

impl fmt::Debug for SavedProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SavedProfile")
            .field("alias", &self.alias)
            .field("email", &"[redacted]")
            .field("org_uuid", &"[redacted]")
            .finish()
    }
}

fn account_rows(payload: &Value) -> Vec<&Value> {
    let Some(rows) = payload.get("accounts").and_then(Value::as_array) else {
        return Vec::new();
    };
    if rows.len() > MAX_PROFILES {
        return Vec::new();
    }
    rows.iter().filter(|row| row.is_object()).collect()
}

fn valid_email(email: &str) -> bool {
    (3..=320).contains(&email.len())
        && email == email.trim()
        && email.contains('@')
        && !email
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
}

fn valid_org_uuid(org: &str) -> bool {
    ORG_UUID_RE.is_match(org) && !org.bytes().all(|b| b == b'0' || b == b'-')
}

fn finite_number(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    if value.is_boolean() {
        return None;
    }
    value.as_f64().filter(|n| n.is_finite())
}

fn active_identities(rows: &[&Value]) -> (BTreeSet<String>, BTreeSet<(String, String)>) {
    let mut aliases = BTreeSet::new();
    let mut pairs = BTreeSet::new();
    for row in rows {
        if row.get("is_active") == Some(&Value::Bool(true)) {
            if let Some(alias) = row.get("alias").and_then(Value::as_str) {
                aliases.insert(alias.to_string());
            }
            if let (Some(email), Some(org)) = (
                row.get("email").and_then(Value::as_str),
                row.get("org_uuid").and_then(Value::as_str),
            ) && !email.is_empty()
                && !org.is_empty()
            {
                pairs.insert((email.to_ascii_lowercase(), org.to_ascii_lowercase()));
            }
        }
    }
    (aliases, pairs)
}

/// Extracts exact, unambiguous, inactive saved profiles from `hotseat list --json`, excluding
/// both active aliases and any saved alias whose email+org matches an active profile.
pub fn saved_inactive_profiles(payload: &Value) -> Vec<SavedProfile> {
    let rows = account_rows(payload);
    let (active_aliases, active_pairs) = active_identities(&rows);
    let mut out = Vec::new();
    for row in &rows {
        if row.get("is_active") != Some(&Value::Bool(false)) {
            continue;
        }
        let Some(alias) = row.get("alias").and_then(Value::as_str) else {
            continue;
        };
        if !ALIAS_RE.is_match(alias) || active_aliases.contains(alias) {
            continue;
        }
        let alias_count = rows
            .iter()
            .filter(|other| other.get("alias").and_then(Value::as_str) == Some(alias))
            .count();
        if alias_count != 1 {
            continue;
        }
        let Some(email) = row.get("email").and_then(Value::as_str) else {
            continue;
        };
        let Some(org_uuid) = row.get("org_uuid").and_then(Value::as_str) else {
            continue;
        };
        if !valid_email(email) || !valid_org_uuid(org_uuid) {
            continue;
        }
        if active_pairs.contains(&(email.to_ascii_lowercase(), org_uuid.to_ascii_lowercase())) {
            continue;
        }
        out.push(SavedProfile {
            alias: alias.to_string(),
            email: email.to_string(),
            org_uuid: org_uuid.to_string(),
        });
    }
    out
}

/// Recognizes explicit authentication / token-expiry / browser-sign-in-required errors reported
/// under `error_code == "provider_error"`. Generic provider errors (5xx, timeouts, rate limits)
/// return `false`.
pub fn is_provider_auth_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("access token expired")
        || lower.contains("token expired")
        || lower.contains("authentication failure")
        || lower.contains("browser sign-in")
        || lower.contains("browser sign in")
        || lower.contains("sign-in is needed")
        || lower.contains("sign in is needed")
        || lower.contains("removed this login")
        || lower.contains("invalid_grant")
        || lower.contains("token has been revoked")
        || lower.contains("re-authenticate")
        || lower.contains("reauthenticate")
}

/// Identifies eligible inactive saved Claude profiles that need authentication repair, ordered
/// with broken auth first, then overdue browser sign-in, then due-soon sign-in.
pub fn repair_candidates(payload: &Value) -> Vec<RepairProfile> {
    let rows = account_rows(payload);
    let by_alias: BTreeMap<&str, &Value> = rows
        .iter()
        .filter_map(|row| row.get("alias").and_then(Value::as_str).map(|a| (a, *row)))
        .collect();
    let mut candidates = Vec::new();
    for profile in saved_inactive_profiles(payload) {
        let Some(row) = by_alias.get(profile.alias.as_str()) else {
            continue;
        };
        let no_usage = row.get("usage").is_none_or(Value::is_null);
        let error_code = row.get("error_code").and_then(Value::as_str);
        let error_msg = row
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let signin_days_left = finite_number(row.get("signin_days_left"));
        let signin_due_soon = row.get("signin_due_soon") == Some(&Value::Bool(true));

        let reason = if error_code == Some("auth_error") && error_msg.is_some() && no_usage {
            Some(RepairReason::AuthError)
        } else if error_code == Some("provider_error")
            && no_usage
            && error_msg.is_some_and(is_provider_auth_error)
        {
            Some(RepairReason::ProviderAuthError)
        } else if signin_days_left.is_some_and(|days| days <= 0.0) {
            Some(RepairReason::SigninOverdue)
        } else if signin_due_soon {
            Some(RepairReason::SigninDueSoon)
        } else {
            None
        };

        if let Some(reason) = reason {
            candidates.push(RepairProfile {
                alias: profile.alias,
                email: profile.email,
                org_uuid: profile.org_uuid,
                reason,
                signin_days_left,
            });
        }
    }
    candidates.sort_by(|a, b| {
        let a_days = a.signin_days_left.unwrap_or(f64::INFINITY);
        let b_days = b.signin_days_left.unwrap_or(f64::INFINITY);
        a.reason
            .cmp(&b.reason)
            .then_with(|| a_days.total_cmp(&b_days))
            .then_with(|| a.alias.cmp(&b.alias))
    });
    candidates
}

fn headroom(value: Option<&Value>) -> bool {
    finite_number(value).is_some_and(|used| (0.0..1.0).contains(&used))
}

fn model_family(name: &str) -> String {
    let lower = name.trim().to_ascii_lowercase();
    for family in ["fable", "opus", "sonnet", "haiku"] {
        if lower.contains(family) {
            return family.to_string();
        }
    }
    lower
}

/// Independently verifies that a fresh `hotseat list --json` reading proves exact identity,
/// non-overdue authentication, and usable quota (including the requested model when specified).
pub fn repair_profile_usable(
    payload: &Value,
    profile: &SavedProfile,
    requested_model: &str,
    read_started_ms: i64,
    now_ms: i64,
) -> bool {
    if read_started_ms <= 0
        || now_ms < read_started_ms
        || now_ms - read_started_ms > FRESH_READ_WINDOW_MS
    {
        return false;
    }
    if let Some(stamp) = payload.get("generated_at") {
        let Some(secs) = finite_number(Some(stamp)) else {
            return false;
        };
        let stamp_ms = (secs * 1000.0).round() as i64;
        if stamp_ms < read_started_ms - 1000 || stamp_ms > now_ms + 1000 {
            return false;
        }
    }
    let rows = account_rows(payload);
    let matching: Vec<&&Value> = rows
        .iter()
        .filter(|row| row.get("alias").and_then(Value::as_str) == Some(profile.alias.as_str()))
        .collect();
    if matching.len() != 1 {
        return false;
    }
    let row = *matching[0];
    if row.get("is_active") != Some(&Value::Bool(false)) {
        return false;
    }
    let email_ok = row
        .get("email")
        .and_then(Value::as_str)
        .is_some_and(|e| e.eq_ignore_ascii_case(&profile.email));
    let org_ok = row
        .get("org_uuid")
        .and_then(Value::as_str)
        .is_some_and(|o| o == profile.org_uuid);
    if !email_ok || !org_ok {
        return false;
    }
    let has_error = row
        .get("error")
        .is_some_and(|e| !e.is_null() && e.as_str() != Some(""));
    let has_error_code = row.get("error_code").is_some_and(|c| !c.is_null());
    if has_error || has_error_code {
        return false;
    }
    if finite_number(row.get("signin_days_left")).is_some_and(|d| d <= 0.0)
        || row.get("signin_due_soon") == Some(&Value::Bool(true))
    {
        return false;
    }
    let Some(usage) = row.get("usage").and_then(Value::as_object) else {
        return false;
    };
    if usage
        .get("status")
        .is_some_and(|s| s.as_str() != Some("allowed"))
        || usage.get("available") == Some(&Value::Bool(false))
        || usage.get("limited") == Some(&Value::Bool(true))
        || usage
            .get("degraded")
            .is_some_and(clarp_kernel::python::truthy)
        || usage
            .get("fallback")
            .is_some_and(clarp_kernel::python::truthy)
        || !headroom(usage.get("used_5h"))
        || !headroom(usage.get("used_7d"))
    {
        return false;
    }
    let requested = requested_model.trim();
    if !requested.is_empty() {
        let req_family = model_family(requested);
        if let Some(blocked) = usage.get("blocked_models") {
            let Some(list) = blocked.as_array() else {
                return false;
            };
            if list.len() > MAX_PROFILES {
                return false;
            }
            for item in list {
                let Some(model) = item.as_str() else {
                    return false;
                };
                if model.eq_ignore_ascii_case(requested) || model_family(model) == req_family {
                    return false;
                }
            }
        }
        if let Some(scoped) = usage.get("scoped") {
            let Some(list) = scoped.as_array() else {
                return false;
            };
            if list.len() > MAX_PROFILES {
                return false;
            }
            for limit in list {
                let Some(obj) = limit.as_object() else {
                    continue;
                };
                let Some(model) = obj.get("model").and_then(Value::as_str) else {
                    continue;
                };
                if (model.eq_ignore_ascii_case(requested) || model_family(model) == req_family)
                    && (obj.get("exhausted") == Some(&Value::Bool(true))
                        || !headroom(obj.get("used")))
                {
                    return false;
                }
            }
        }
    }
    true
}

/// Closed repair outcome codes (matches `clarp.claude-login-repair/1` plus internal states).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairCode {
    Started,
    Repaired,
    AlreadyOk,
    NeedsUser,
    IdentityMismatch,
    TransientFailure,
    Cooldown,
    Interrupted,
    Verified,
}

impl RepairCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Repaired => "repaired",
            Self::AlreadyOk => "already_ok",
            Self::NeedsUser => "needs_user",
            Self::IdentityMismatch => "identity_mismatch",
            Self::TransientFailure => "transient_failure",
            Self::Cooldown => "cooldown",
            Self::Interrupted => "interrupted",
            Self::Verified => "verified",
        }
    }
}

/// Strict parsed receipt from `claude-login repair ... --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepairReceipt {
    pub code: RepairCode,
    pub detail_code: String,
    pub cleanup_confirmed: bool,
}

struct StrictReceiptVisitor;

impl<'de> de::Visitor<'de> for StrictReceiptVisitor {
    type Value = (String, String, String, bool);

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a strict clarp.claude-login-repair/1 JSON object")
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: de::MapAccess<'de>,
    {
        let mut schema: Option<String> = None;
        let mut code: Option<String> = None;
        let mut detail_code: Option<String> = None;
        let mut cleanup_confirmed: Option<bool> = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "schema" => {
                    if schema.is_some() {
                        return Err(de::Error::duplicate_field("schema"));
                    }
                    schema = Some(map.next_value()?);
                }
                "code" => {
                    if code.is_some() {
                        return Err(de::Error::duplicate_field("code"));
                    }
                    code = Some(map.next_value()?);
                }
                "detail_code" => {
                    if detail_code.is_some() {
                        return Err(de::Error::duplicate_field("detail_code"));
                    }
                    detail_code = Some(map.next_value()?);
                }
                "cleanup_confirmed" => {
                    if cleanup_confirmed.is_some() {
                        return Err(de::Error::duplicate_field("cleanup_confirmed"));
                    }
                    cleanup_confirmed = Some(map.next_value()?);
                }
                other => {
                    return Err(de::Error::unknown_field(
                        other,
                        &["schema", "code", "detail_code", "cleanup_confirmed"],
                    ));
                }
            }
        }
        let schema = schema.ok_or_else(|| de::Error::missing_field("schema"))?;
        let code = code.ok_or_else(|| de::Error::missing_field("code"))?;
        let detail_code = detail_code.ok_or_else(|| de::Error::missing_field("detail_code"))?;
        let cleanup_confirmed =
            cleanup_confirmed.ok_or_else(|| de::Error::missing_field("cleanup_confirmed"))?;
        Ok((schema, code, detail_code, cleanup_confirmed))
    }
}

struct StrictReceiptRaw(String, String, String, bool);

impl<'de> Deserialize<'de> for StrictReceiptRaw {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let (schema, code, detail_code, cleanup_confirmed) =
            deserializer.deserialize_map(StrictReceiptVisitor)?;
        Ok(Self(schema, code, detail_code, cleanup_confirmed))
    }
}

fn allowed_detail(code: RepairCode, detail: &str) -> bool {
    match code {
        RepairCode::Repaired | RepairCode::AlreadyOk => detail == "identity_verified",
        RepairCode::NeedsUser => detail == "verification_required",
        RepairCode::IdentityMismatch => matches!(detail, "invalid_profile" | "identity_changed"),
        RepairCode::Cooldown => matches!(
            detail,
            "profile_busy"
                | "active_profile"
                | "token_or_identity_changed"
                | "activation_busy"
                | "cleanup_uncertain"
        ),
        RepairCode::TransientFailure => matches!(
            detail,
            "cleanup_uncertain"
                | "timeout"
                | "exchange_failed"
                | "child_failed"
                | "invalid_exchange"
                | "invalid_child_outcome"
                | "interrupted"
                | "controller_failed"
                | "publication_unverified"
                | "unsupported_root"
        ),
        RepairCode::Started | RepairCode::Interrupted | RepairCode::Verified => false,
    }
}

/// Parses and validates a strict `clarp.claude-login-repair/1` receipt.
pub fn parse_repair_receipt(raw: &[u8]) -> Result<RepairReceipt, &'static str> {
    if raw.len() > OUTPUT_BYTES {
        return Err("invalid_primitive_receipt");
    }
    let text = std::str::from_utf8(raw).map_err(|_| "invalid_primitive_receipt")?;
    let StrictReceiptRaw(schema, code_str, detail_code, cleanup_confirmed) =
        serde_json::from_str::<StrictReceiptRaw>(text).map_err(|_| "invalid_primitive_receipt")?;
    if schema != REPAIR_SCHEMA {
        return Err("invalid_primitive_receipt");
    }
    let code = match code_str.as_str() {
        "repaired" => RepairCode::Repaired,
        "already_ok" => RepairCode::AlreadyOk,
        "needs_user" => RepairCode::NeedsUser,
        "identity_mismatch" => RepairCode::IdentityMismatch,
        "transient_failure" => RepairCode::TransientFailure,
        "cooldown" => RepairCode::Cooldown,
        _ => return Err("invalid_primitive_receipt"),
    };
    if !allowed_detail(code, &detail_code) {
        return Err("invalid_primitive_receipt");
    }
    if matches!(
        detail_code.as_str(),
        "publication_unverified" | "cleanup_uncertain"
    ) && cleanup_confirmed
    {
        return Err("invalid_primitive_receipt");
    }
    if matches!(code, RepairCode::Repaired | RepairCode::AlreadyOk)
        && (!cleanup_confirmed || detail_code != "identity_verified")
    {
        return Err("invalid_primitive_receipt");
    }
    Ok(RepairReceipt {
        code,
        detail_code,
        cleanup_confirmed,
    })
}
