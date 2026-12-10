//! Optional small-decision judgment service (junk transcript filtering and working-label checks).
//! Delegates provider resolution, circuit breaking, request/response framing, and settings
//! validation to [`clarp_vocabulary::judge`] while keeping only HTTP transport and Axum routes here.
use crate::edge::{ApiError, App};
use axum::{Json, body::Bytes, extract::State, http::StatusCode};
use clarp_vocabulary::judge::{
    self as domain, JUNK_SYSTEM_PROMPT, LABELS_SYSTEM_PROMPT, ProviderAvailability, SITES,
    SettingsSnapshot,
};
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) use clarp_vocabulary::judge::{Judge, Provider, Resolved};
#[cfg(test)]
pub(crate) use clarp_vocabulary::judge::{normalize_provider, parse_json_text, parse_junk_probability};

fn budget(dir: &crate::fleet::Directory) -> u64 {
    domain::parse_timeout_setting(dir.setting("judgments.timeout_ms"))
}

fn configured_provider(dir: &crate::fleet::Directory) -> &'static str {
    dir.setting("judgments.provider")
        .and_then(domain::normalize_provider)
        .unwrap_or("auto")
}

fn configured_model(dir: &crate::fleet::Directory) -> String {
    domain::normalize_model_override(dir.setting("judgments.model"))
}

/// Resolve the active decision-model provider, credential, and model for this Host.
/// In `"auto"` mode, preserves backwards compatibility by preferring `"typesafe"` when its key is
/// configured, otherwise selecting the first available key among OpenAI, Anthropic, and Google.
pub(crate) fn resolve(app: &App) -> Option<Resolved> {
    let dir = app.fleet.directory();
    let configured = configured_provider(&dir);
    let model_override = configured_model(&dir);
    domain::resolve_provider(configured, &model_override, |name| app.ears.key(name))
}

fn provider_endpoint(app: &App, provider: Provider, model: &str) -> String {
    domain::provider_endpoint(&app.config.judge_endpoint, provider, model)
}

pub(crate) async fn post(
    url: String,
    key: String,
    state: Value,
    timeout: u64,
) -> Result<Value, bool> {
    post_headers(
        url,
        vec![("Authorization".into(), format!("Bearer {key}"))],
        state,
        timeout,
    )
    .await
}

async fn post_headers(
    url: String,
    headers: Vec<(String, String)>,
    body: Value,
    timeout: u64,
) -> Result<Value, bool> {
    tokio::task::spawn_blocking(move || {
        let client: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_millis(timeout)))
            .max_redirects(0)
            .http_status_as_error(false)
            .build()
            .into();
        let mut req = client.post(url);
        for (name, value) in &headers {
            req = req.header(name, value);
        }
        let mut response = req.send_json(body).map_err(|_| false)?;
        if !response.status().is_success() {
            return Err(response.status().as_u16() == 402);
        }
        let answer: Value = response.body_mut().read_json().map_err(|_| false)?;
        Ok(answer)
    })
    .await
    .unwrap_or(Err(false))
}

async fn call_chat_json(
    url: String,
    provider: Provider,
    key: String,
    model: String,
    system_prompt: &str,
    user_payload: Value,
    timeout: u64,
) -> Result<(Value, i64, i64), bool> {
    let spec = domain::build_chat_request(provider, &key, &model, system_prompt, &user_payload)
        .ok_or(false)?;
    let raw = post_headers(url, spec.headers, spec.body, timeout).await?;
    domain::parse_chat_response(provider, &raw).ok_or(false)
}

/// Evaluate a batch of label-audit questions through the configured decision-model provider,
/// returning a normalized response shape `{"answers": ..., "usage": {"input_tokens", "output_tokens"}}`.
pub(crate) async fn evaluate_batch(
    app: &App,
    resolved: &Resolved,
    mut body: Value,
    timeout: u64,
) -> Result<Value, bool> {
    let url = provider_endpoint(app, resolved.provider, &resolved.model);
    if resolved.provider == Provider::TypeSafe {
        body["model"] = json!(resolved.model);
        return post(url, resolved.key.clone(), body, timeout).await;
    }
    let payload = json!({
        "state": body["state"],
        "questions": body["questions"]
    });
    let (parsed, input_tokens, output_tokens) = call_chat_json(
        url,
        resolved.provider,
        resolved.key.clone(),
        resolved.model.clone(),
        LABELS_SYSTEM_PROMPT,
        payload,
        timeout,
    )
    .await?;
    Ok(domain::normalize_batch_response(
        parsed,
        input_tokens,
        output_tokens,
    ))
}

pub async fn kept(app: &App, text: String) -> String {
    let directory = app.fleet.directory();
    let enabled = |k: &str| directory.setting(k) == Some("true");
    let judge = &app.ears.judge;
    let fallback = || clarp_kernel::heard::kept(&text);
    if !enabled("judgments.enabled") || !enabled("judgments.junk") || judge.remaining() > 0.0 {
        return fallback();
    }
    let Some(resolved) = resolve(app) else {
        return fallback();
    };
    let timeout = budget(&directory);
    let url = provider_endpoint(app, resolved.provider, &resolved.model);
    let verdict = match resolved.provider {
        Provider::TypeSafe => {
            let state = json!({
                "model": resolved.model,
                "state": {"transcript": text},
                "questions": {"junk": *clarp_kernel::vocabulary::JUNK_QUESTION}
            });
            post(url, resolved.key, state, timeout)
                .await
                .and_then(|answer| domain::parse_junk_probability(&answer).ok_or(false))
        }
        other => {
            let payload = json!({
                "state": {"transcript": text},
                "question": *clarp_kernel::vocabulary::JUNK_QUESTION
            });
            call_chat_json(
                url,
                other,
                resolved.key,
                resolved.model,
                JUNK_SYSTEM_PROMPT,
                payload,
                timeout,
            )
            .await
            .and_then(|(parsed, _, _)| domain::parse_junk_probability(&parsed).ok_or(false))
        }
    };
    match verdict {
        Ok(n) => {
            judge.record(true, false);
            clarp_kernel::vocabulary::judged_text(&text, Some(n))
        }
        Err(billing) => {
            judge.record(false, billing);
            fallback()
        }
    }
}

fn provider_availability(app: &App) -> ProviderAvailability {
    ProviderAvailability {
        openai: app.ears.key("openai").is_some(),
        anthropic: app.ears.key("anthropic").is_some(),
        google: app.ears.key("gemini").is_some(),
        typesafe: app.ears.key("typesafe").is_some(),
    }
}

fn status(app: &App) -> Value {
    let dir = app.fleet.directory();
    let sites: serde_json::Map<_, _> = SITES
        .iter()
        .map(|s| {
            (
                s.to_string(),
                json!(dir.setting(&format!("judgments.{s}")) == Some("true")),
            )
        })
        .collect();
    let provider = configured_provider(&dir);
    let model = configured_model(&dir);
    let resolved = resolve(app);
    domain::build_status(SettingsSnapshot {
        enabled: dir.setting("judgments.enabled") == Some("true"),
        timeout_ms: budget(&dir),
        breaker_remaining_secs: app.ears.judge.remaining(),
        provider,
        model: &model,
        sites,
        resolved: resolved.as_ref(),
    })
}

pub async fn get(State(app): State<App>) -> Json<Value> {
    Json(domain::build_settings_response(
        status(&app),
        provider_availability(&app),
    ))
}

pub async fn set(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    let data: Value = serde_json::from_slice(&body)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, "bad json"))?;
    let changes = domain::validate_settings_patch(&data)
        .map_err(|why| ApiError::new(StatusCode::BAD_REQUEST, why))?;
    app.fleet.set(changes).await?;
    app.ears.judge.record(true, false);
    Ok(Json(json!({
        "ok": true,
        "settings": status(&app),
        "available_providers": domain::available_providers(provider_availability(&app)),
        "recommended_models": domain::recommended_models()
    })))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    #[test]
    fn advertised_sites_only_include_implemented_ones() {
        assert_eq!(SITES, ["junk", "labels"]);
    }

    #[test]
    fn provider_normalization_keeps_aliases_and_rejects_unknowns() {
        assert_eq!(normalize_provider(""), Some("auto"));
        assert_eq!(normalize_provider("AUTO"), Some("auto"));
        assert_eq!(normalize_provider("openai"), Some("openai"));
        assert_eq!(normalize_provider("anthropic"), Some("anthropic"));
        assert_eq!(normalize_provider("google"), Some("google"));
        assert_eq!(normalize_provider("gemini"), Some("google"));
        assert_eq!(normalize_provider("typesafe"), Some("typesafe"));
        assert_eq!(normalize_provider("jev"), Some("typesafe"));
        assert_eq!(normalize_provider("unknown-provider"), None);
    }

    #[test]
    fn junk_probability_parses_typed_api_and_llm_json_shapes() {
        assert_eq!(
            parse_junk_probability(&json!({"answers":{"junk":{"noul":0.85}}})),
            Some(0.85)
        );
        assert_eq!(
            parse_junk_probability(&json!({"answers":{"junk":{"noul":null}}})),
            Some(0.0)
        );
        assert_eq!(
            parse_junk_probability(&json!({"answers":{"junk":"0.75"}})),
            Some(0.75)
        );
        assert_eq!(parse_junk_probability(&json!({"junk": 0.9})), Some(0.9));
        assert_eq!(parse_junk_probability(&json!({"noul": 0.1})), Some(0.1));
        assert_eq!(parse_junk_probability(&json!({"other": 1})), None);
    }

    #[test]
    fn strip_code_fences_unwraps_markdown_json() {
        let fenced = "```json\n{\"answers\":{\"junk\":{\"noul\":0.92}}}\n```";
        let parsed = parse_json_text(fenced).unwrap();
        assert_eq!(parse_junk_probability(&parsed), Some(0.92));
    }

    #[tokio::test]
    async fn openai_chat_json_dispatch_parses_junk_and_tokens() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut lines = Vec::new();
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                lines.push(line.trim().to_lowercase());
            }
            assert!(lines.iter().any(|l| l == "authorization: bearer sk-test"));
            let length: usize = lines
                .iter()
                .find_map(|l| l.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut bytes = vec![0; length];
            reader.read_exact(&mut bytes).unwrap();
            let request: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(request["model"], "gpt-4.1-nano");
            assert_eq!(request["response_format"]["type"], "json_object");
            let body = json!({
                "choices": [{
                    "message": {
                        "content": "{\"answers\":{\"junk\":{\"noul\":0.91}}}"
                    }
                }],
                "usage": { "prompt_tokens": 42, "completion_tokens": 11 }
            })
            .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            request
        });
        let (parsed, input_tokens, output_tokens) = call_chat_json(
            url,
            Provider::OpenAi,
            "sk-test".into(),
            "gpt-4.1-nano".into(),
            JUNK_SYSTEM_PROMPT,
            json!({"state":{"transcript":"Thank you for watching!"}}),
            2000,
        )
        .await
        .unwrap();
        assert_eq!(parse_junk_probability(&parsed), Some(0.91));
        assert_eq!((input_tokens, output_tokens), (42, 11));
        let req = peer.join().unwrap();
        assert_eq!(req["messages"][0]["role"], "system");
    }

    #[tokio::test]
    async fn openai_chat_json_surfaces_billing_and_transport_errors_for_fallback() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        let _peer = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            write!(
                stream,
                "HTTP/1.1 402 Payment Required\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            )
            .unwrap();
        });
        let err = call_chat_json(
            url,
            Provider::OpenAi,
            "sk-test".into(),
            "gpt-4.1-nano".into(),
            JUNK_SYSTEM_PROMPT,
            json!({"state":{"transcript":"hello"}}),
            2000,
        )
        .await
        .unwrap_err();
        assert!(err, "402 should report billing=true");
    }
}
