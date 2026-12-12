use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use org_core::{now_ms, record_audit, ApiError, AppState, Principal};
use regex::Regex;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::OnceLock;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/agents/transfer", post(transfer_agent))
        .route("/v1/agents", get(list_agents))
        .route("/v1/agents/{id}/turns", post(post_agent_turn))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub role: String,
    pub text: String,
}

#[derive(Debug, Deserialize)]
pub struct TransferAgentRequest {
    pub name: String,
    pub group_slug: String,
    #[serde(default = "default_mode")]
    pub mode: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub transcript: Vec<TranscriptEntry>,
}

fn default_mode() -> String {
    "clean_handoff".to_string()
}

#[derive(Debug, Serialize)]
pub struct SharedAgentView {
    pub agent_id: String,
    pub name: String,
    pub group_slug: String,
    pub mode: String,
    pub summary: String,
    pub skills: Vec<String>,
    pub artifacts: Vec<String>,
    pub transcript: Vec<TranscriptEntry>,
    pub redactions_count: usize,
    pub redacted_fields: Vec<String>,
    pub created_by: String,
    pub created_at: i64,
}

#[derive(Debug, Deserialize)]
struct ListAgentsQuery {
    #[serde(default)]
    group_slug: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct PostTurnRequest {
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

struct DlpRule {
    regex: Regex,
    replacement: &'static str,
}

fn dlp_rules() -> &'static [DlpRule] {
    static RULES: OnceLock<Vec<DlpRule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let specs: &[(&str, &str)] = &[
            (
                r"-{5}BEGIN [A-Z0-9 ]*PRIVATE KEY-{5}[\s\S]*?-{5}END [A-Z0-9 ]*PRIVATE KEY-{5}",
                "[REDACTED:PRIVATE_KEY]",
            ),
            (
                r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{6,}",
                "Bearer [REDACTED:TOKEN]",
            ),
            (r"\bsk-[A-Za-z0-9_-]{8,}\b", "[REDACTED:API_KEY]"),
            (
                r"\b(?:ghp|gho)_[A-Za-z0-9]{10,}\b|\bgithub_pat_[A-Za-z0-9_]{16,}\b",
                "[REDACTED:GITHUB_TOKEN]",
            ),
            (r"\bxox[baprs]-[A-Za-z0-9-]{8,}\b", "[REDACTED:SLACK_TOKEN]"),
            (r"\bAKIA[0-9A-Z]{16}\b", "[REDACTED:AWS_KEY]"),
            (
                r"(?:/home/[A-Za-z0-9._-]+|/Users/[A-Za-z0-9._-]+)(?:/[^\s\x22'`<>|;)]*)?",
                "[REDACTED:LOCAL_PATH]",
            ),
        ];
        specs
            .iter()
            .filter_map(|(pat, rep)| {
                Regex::new(pat).ok().map(|regex| DlpRule {
                    regex,
                    replacement: rep,
                })
            })
            .collect()
    })
}

/// Scrubs sensitive credentials, tokens, private keys, and local user home paths from `input`.
/// Returns `(scrubbed_text, redactions_count)`.
pub fn scrub_text(input: &str) -> (String, usize) {
    let mut current = input.to_string();
    let mut count = 0usize;
    for rule in dlp_rules() {
        let matches = rule.regex.find_iter(&current).count();
        if matches > 0 {
            count += matches;
            current = rule
                .regex
                .replace_all(&current, rule.replacement)
                .into_owned();
        }
    }
    (current, count)
}

fn format_attributed_prompt(display_name: &str, body: &str) -> String {
    let cleaned: String = display_name
        .chars()
        .filter(|ch| !matches!(ch, '\r' | '\n' | '[' | ']'))
        .collect();
    let trimmed = cleaned.trim();
    let label = if trimmed.is_empty() {
        "Unknown"
    } else {
        trimmed
    };
    format!("[{label}]: {body}")
}

async fn transfer_agent(
    State(state): State<AppState>,
    principal: Principal,
    Json(req): Json<TransferAgentRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "guest_forbidden",
            "external guests cannot transfer or create shared org agents",
        ));
    }
    if req.name.trim().is_empty() || req.group_slug.trim().is_empty() {
        return Err(ApiError::bad_request(
            "invalid_agent",
            "name and group_slug must be non-empty",
        ));
    }
    if !matches!(req.mode.as_str(), "clean_handoff" | "scrubbed_history") {
        return Err(ApiError::bad_request(
            "invalid_mode",
            "mode must be 'clean_handoff' or 'scrubbed_history'",
        ));
    }
    if !principal.is_org_admin() && !principal.is_member_of(&req.group_slug) {
        return Err(ApiError::forbidden(
            "forbidden_group",
            "caller does not belong to the target group",
        ));
    }

    let mut total_redactions = 0usize;
    let mut redacted_fields = Vec::new();

    let (scrubbed_name, name_redactions) = scrub_text(&req.name);
    if name_redactions > 0 {
        total_redactions += name_redactions;
        redacted_fields.push("name".to_string());
    }

    let (scrubbed_summary, summary_redactions) = scrub_text(&req.summary);
    if summary_redactions > 0 {
        total_redactions += summary_redactions;
        redacted_fields.push("summary".to_string());
    }

    let mut scrubbed_transcript = Vec::new();
    for (idx, entry) in req.transcript.iter().enumerate() {
        let (clean_text, n) = scrub_text(&entry.text);
        if n > 0 {
            total_redactions += n;
            redacted_fields.push(format!("transcript[{idx}].text"));
        }
        if req.mode == "scrubbed_history" {
            scrubbed_transcript.push(TranscriptEntry {
                role: entry.role.clone(),
                text: clean_text,
            });
        }
    }

    let agent_id = format!("agt_{}", uuid::Uuid::new_v4().simple());
    let now = now_ms();
    let skills_json = serde_json::to_string(&req.skills)?;
    let artifacts_json = serde_json::to_string(&req.artifacts)?;
    let transcript_json = serde_json::to_string(&scrubbed_transcript)?;
    let redacted_fields_json = serde_json::to_string(&redacted_fields)?;

    state.db.with_active_account(&principal, |conn| {
        conn.execute(
            "INSERT INTO shared_agents (
                id, name, group_slug, mode, summary, skills_json, artifacts_json,
                transcript_json, redactions_count, redacted_fields_json, created_by, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                agent_id,
                scrubbed_name,
                req.group_slug,
                req.mode,
                scrubbed_summary,
                skills_json,
                artifacts_json,
                transcript_json,
                total_redactions as i64,
                redacted_fields_json,
                principal.user_id,
                now
            ],
        )?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "agent.transfer",
            &format!("agent:{agent_id}"),
            "allowed",
            &json!({
                "agent_id": agent_id,
                "group_slug": req.group_slug,
                "mode": req.mode,
                "redactions_count": total_redactions,
                "redacted_fields": redacted_fields,
            }),
        )?;
        Ok(())
    })?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "agent_id": agent_id,
            "name": scrubbed_name,
            "group_slug": req.group_slug,
            "mode": req.mode,
            "summary": scrubbed_summary,
            "redactions_count": total_redactions,
            "redacted_fields": redacted_fields,
            "created_at": now,
        })),
    ))
}

async fn list_agents(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListAgentsQuery>,
) -> Result<Json<Value>, ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "guest_forbidden",
            "external guests cannot list shared org agents",
        ));
    }

    if let Some(ref slug) = query.group_slug {
        if !principal.is_org_admin() && !principal.is_member_of(slug) {
            return Err(ApiError::forbidden(
                "forbidden_group",
                "caller does not have access to this group's agents",
            ));
        }
    }

    let agents = state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, name, group_slug, mode, summary, skills_json, artifacts_json,
                    transcript_json, redactions_count, redacted_fields_json, created_by, created_at
             FROM shared_agents
             ORDER BY created_at ASC, id ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let group_slug: String = r.get(2)?;
            if let Some(ref wanted) = query.group_slug {
                if &group_slug != wanted {
                    continue;
                }
            }
            if !principal.is_org_admin() && !principal.is_member_of(&group_slug) {
                continue;
            }
            let skills_json: String = r.get(5)?;
            let artifacts_json: String = r.get(6)?;
            let transcript_json: String = r.get(7)?;
            let redactions_count: i64 = r.get(8)?;
            let redacted_fields_json: String = r.get(9)?;
            out.push(SharedAgentView {
                agent_id: r.get(0)?,
                name: r.get(1)?,
                group_slug,
                mode: r.get(3)?,
                summary: r.get(4)?,
                skills: serde_json::from_str(&skills_json).unwrap_or_default(),
                artifacts: serde_json::from_str(&artifacts_json).unwrap_or_default(),
                transcript: serde_json::from_str(&transcript_json).unwrap_or_default(),
                redactions_count: usize::try_from(redactions_count).unwrap_or(0),
                redacted_fields: serde_json::from_str(&redacted_fields_json).unwrap_or_default(),
                created_by: r.get(10)?,
                created_at: r.get(11)?,
            });
        }
        Ok(out)
    })?;

    Ok(Json(json!({ "agents": agents })))
}

async fn post_agent_turn(
    State(state): State<AppState>,
    principal: Principal,
    Path(agent_id): Path<String>,
    Json(req): Json<PostTurnRequest>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if principal.is_external_guest() {
        return Err(ApiError::forbidden(
            "guest_forbidden",
            "external guests cannot post turns to shared org agents",
        ));
    }

    let body = req
        .body
        .or(req.prompt)
        .or(req.text)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| ApiError::bad_request("empty_body", "turn body must be non-empty"))?;

    let turn_id = format!("trn_{}", uuid::Uuid::new_v4().simple());
    let attributed_prompt = format_attributed_prompt(&principal.display_name, &body);
    let now = now_ms();

    state.db.with_active_account(&principal, |conn| {
        let group_slug: Option<String> = conn
            .query_row(
                "SELECT group_slug FROM shared_agents WHERE id = ?1",
                params![agent_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(group_slug) = group_slug else {
            return Err(ApiError::not_found(
                "agent_not_found",
                "shared agent not found",
            ));
        };
        if !principal.is_org_admin() && !principal.is_member_of(&group_slug) {
            return Err(ApiError::forbidden(
                "forbidden_group",
                "caller does not have access to this shared agent's group",
            ));
        }
        conn.execute(
            "INSERT INTO agent_turns (id, agent_id, from_user_id, from_display_name, body, attributed_prompt, ts_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                turn_id,
                agent_id,
                principal.user_id,
                principal.display_name,
                body,
                attributed_prompt,
                now
            ],
        )?;
        record_audit(
            conn,
            Some(&principal.user_id),
            "agent.turn",
            &format!("agent:{agent_id}"),
            "allowed",
            &json!({
                "turn_id": turn_id,
                "agent_id": agent_id,
                "group_slug": group_slug,
            }),
        )?;
        Ok(())
    })?;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "turn_id": turn_id,
            "agent_id": agent_id,
            "from_user_id": principal.user_id,
            "from_display_name": principal.display_name,
            "attributed_prompt": attributed_prompt,
            "ts_ms": now,
        })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use org_core::{create_test_user_and_token, verify_audit_chain, Role};
    use tower::ServiceExt;

    async fn send_json(
        app: &Router,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("Authorization", format!("Bearer {token}"));
        let req = match body {
            Some(v) => builder
                .header("Content-Type", "application/json")
                .body(Body::from(v.to_string()))
                .expect("build req"),
            None => builder.body(Body::empty()).expect("build req"),
        };
        let resp = app.clone().oneshot(req).await.expect("oneshot");
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .expect("body");
        let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, val)
    }

    #[tokio::test]
    async fn agent_transfer_scrubs_all_dlp_patterns_and_attributes_turns() {
        let state = AppState::new_in_memory("Acme DLP").expect("state");
        let (_alice_id, alice_tok) = create_test_user_and_token(
            &state,
            "alice@acme.test",
            "Alice",
            Role::Member,
            &["sales"],
            &[],
        )
        .expect("alice");
        let (_bob_id, bob_tok) = create_test_user_and_token(
            &state,
            "bob@acme.test",
            "Bob",
            Role::Member,
            &["sales"],
            &[],
        )
        .expect("bob");
        let (_eng_id, eng_tok) = create_test_user_and_token(
            &state,
            "eng@acme.test",
            "Eng Carol",
            Role::Member,
            &["engineering"],
            &[],
        )
        .expect("eng");

        let app = router().with_state(state.clone());

        let pem_begin = concat!("-----", "BEGIN EC PRIVATE KEY", "-----");
        let pem_end = concat!("-----", "END EC PRIVATE KEY", "-----");
        let secret_transcript = format!(
            "Tokens: sk-proj-9988776655443322, ghp_1234567890abcdef1234, gho_abcdef1234567890abcd, \
             xoxb-1122334455-abcdef, AKIAIOSFODNN7EXAMPLE, Authorization: Bearer my_secret_jwt_99, \
             paths /home/alice/creds.json and /Users/alice/.env \
             {pem_begin}\nMHcCAQEEIExampleSecretBytes\n{pem_end}"
        );

        let (st, created) = send_json(
            &app,
            "POST",
            "/v1/agents/transfer",
            &alice_tok,
            Some(json!({
                "name": "Sales RFP Helper",
                "group_slug": "sales",
                "mode": "scrubbed_history",
                "summary": "Uses key sk-ant-secretkey123456 from /home/alice/project",
                "skills": ["sales-rfp"],
                "artifacts": ["art-1"],
                "transcript": [
                    {"role": "user", "text": secret_transcript}
                ]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        let agent_id = created["agent_id"].as_str().expect("agent_id").to_string();
        assert!(created["redactions_count"].as_u64().unwrap_or(0) >= 11);
        let fields = created["redacted_fields"]
            .as_array()
            .expect("redacted_fields");
        assert!(fields.contains(&json!("summary")));
        assert!(fields.contains(&json!("transcript[0].text")));

        // Verify stored agent via GET /v1/agents?group_slug=sales has zero leaked secrets.
        let (st, listed) =
            send_json(&app, "GET", "/v1/agents?group_slug=sales", &bob_tok, None).await;
        assert_eq!(st, StatusCode::OK);
        let raw_list = listed.to_string();
        for forbidden in [
            "sk-proj-998877",
            "sk-ant-secretkey",
            "ghp_123456",
            "gho_abcdef",
            "xoxb-112233",
            "AKIAIOSFODNN7EXAMPLE",
            "my_secret_jwt_99",
            "MHcCAQEEIExampleSecretBytes",
            "/home/alice",
            "/Users/alice",
        ] {
            assert!(
                !raw_list.contains(forbidden),
                "leaked secret {forbidden} in {raw_list}"
            );
        }

        // Engineering member cannot list sales agents or post turns to a sales agent.
        let (st, _) = send_json(&app, "GET", "/v1/agents?group_slug=sales", &eng_tok, None).await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        let (st, _) = send_json(
            &app,
            "POST",
            &format!("/v1/agents/{agent_id}/turns"),
            &eng_tok,
            Some(json!({"body": "unauthorized turn"})),
        )
        .await;
        assert_eq!(st, StatusCode::FORBIDDEN);

        // Alice and Bob post multi-user attributed turns.
        let (st, t1) = send_json(
            &app,
            "POST",
            &format!("/v1/agents/{agent_id}/turns"),
            &alice_tok,
            Some(json!({"body": "Draft Q4 proposal"})),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(t1["attributed_prompt"], json!("[Alice]: Draft Q4 proposal"));

        let (st, t2) = send_json(
            &app,
            "POST",
            &format!("/v1/agents/{agent_id}/turns"),
            &bob_tok,
            Some(json!({"body": "Add enterprise SLA tier"})),
        )
        .await;
        assert_eq!(st, StatusCode::CREATED);
        assert_eq!(
            t2["attributed_prompt"],
            json!("[Bob]: Add enterprise SLA tier")
        );

        let (ok, checked) = state
            .db
            .with_conn(verify_audit_chain)
            .expect("verify audit");
        assert!(ok);
        assert!(checked >= 3);
    }
}
