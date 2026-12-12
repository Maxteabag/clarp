//! Native Rust `gateway` streaming lane: OpenAI-compatible SSE client with Prompt Shield,
//! Egress DLP auto-rerouting, and Streamable HTTP MCP tool execution.
//!
//! Zero external CLI subprocesses and zero raw bash/shell execution.

use std::collections::BTreeMap;
use std::io::BufRead as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clarp_actor::ShimOrder;
use clarp_org::{
    EffectivePolicy, InboundRoomMessage, PolicyBundle, apply_prompt_shield, scrub_egress,
};
use clarp_ports::clock::Clock;
use clarp_spool::{Entry, Record, ShimEvent, SpoolWriter};
use serde_json::{Value, json};

use crate::config::EffectiveGateway;
use crate::launcher::Told;

pub use super::gateway_mcp::GatewayMcpEndpoint;
use super::gateway_mcp::ToolCatalog;

/// Default maximum tool-call loop iterations per gateway turn.
const DEFAULT_MAX_TOOL_ROUNDS: usize = 8;

/// Input specification for a native gateway turn.
#[derive(Debug, Clone)]
pub struct GatewayTurnRequest {
    pub base_url: String,
    pub api_key: String,
    pub user_id: String,
    pub session: String,
    pub profile: String,
    pub effort: Option<String>,
    pub profiles: Vec<clarp_org::ModelProfile>,
    pub dlp_fallback_profile: Option<String>,
    pub system_prompt: Option<String>,
    pub prompt: String,
    pub mcp_servers: Vec<GatewayMcpEndpoint>,
    pub org_policy: Option<EffectivePolicy>,
    pub max_tool_rounds: usize,
}

/// Non-secret summary returned when a native gateway turn finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayTurnOutcome {
    pub final_reply: String,
    pub effective_profile: String,
    pub dlp_rerouted: bool,
    pub dlp_rerouted_to: Option<String>,
    pub dlp_categories: Vec<String>,
    pub tool_calls_executed: usize,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

#[derive(Debug, Default)]
struct AccumulatedToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
struct StreamRound {
    content: String,
    tool_calls: Vec<AccumulatedToolCall>,
    tokens_in: u64,
    tokens_out: u64,
}

/// Tracks active routing profile and non-secret DLP reroute state across a turn's rounds.
struct DlpTracker<'a> {
    active_profile: String,
    fallback_profile: Option<&'a str>,
    rerouted: bool,
    rerouted_to: Option<String>,
    categories: Vec<String>,
    notice_emitted: bool,
}

impl<'a> DlpTracker<'a> {
    fn new(profile: &str, fallback_profile: Option<&'a str>) -> Self {
        let trimmed = profile.trim();
        Self {
            active_profile: if trimmed.is_empty() {
                "default".to_string()
            } else {
                trimmed.to_string()
            },
            fallback_profile: fallback_profile.map(str::trim).filter(|s| !s.is_empty()),
            rerouted: false,
            rerouted_to: None,
            categories: Vec::new(),
            notice_emitted: false,
        }
    }

    fn note_trigger(&mut self, categories: &[String], emit: &mut impl FnMut(&Value)) {
        for cat in categories {
            if !self.categories.contains(cat) {
                self.categories.push(cat.clone());
            }
        }
        if let Some(fallback) = self.fallback_profile {
            if self.active_profile != fallback {
                self.active_profile = fallback.to_string();
            }
            self.rerouted = true;
            self.rerouted_to = Some(fallback.to_string());
            if !self.notice_emitted {
                self.notice_emitted = true;
                emit(&json!({"type": "model", "model": fallback}));
                emit(&json!({
                    "type": "notice",
                    "code": "dlp_rerouted",
                    "text": format!(
                        "Sensitive content detected; automatically routed request to private profile '{fallback}'."
                    ),
                }));
            }
        }
    }

    fn shield_and_scrub(
        &mut self,
        session: &str,
        sender: &str,
        trust_tier: &str,
        text: &str,
        seq: u64,
        emit: &mut impl FnMut(&Value),
    ) -> String {
        let inbound = InboundRoomMessage {
            id: format!("gw-{session}-{seq}"),
            room_id: session.to_string(),
            seq,
            from_user_id: sender.to_string(),
            from_display_name: sender.to_string(),
            from_agent: None,
            trust_tier: trust_tier.to_string(),
            body: text.to_string(),
        };
        let shielded = apply_prompt_shield(&inbound);
        let candidate = if shielded.injection_detected
            || shielded.trust_tier == clarp_org::TrustTier::ExternalPeer
        {
            shielded.framed_prompt
        } else {
            text.to_string()
        };
        let dlp = scrub_egress(&candidate);
        if dlp.redactions_count > 0 {
            self.note_trigger(&dlp.redacted_categories, emit);
        }
        dlp.scrubbed
    }

    fn scrub_messages(&mut self, messages: &mut [Value], emit: &mut impl FnMut(&Value)) {
        for msg in messages.iter_mut() {
            if let Some(content) = msg.get("content").and_then(Value::as_str).map(str::to_owned) {
                let dlp = scrub_egress(&content);
                if dlp.redactions_count > 0 {
                    msg["content"] = Value::String(dlp.scrubbed);
                    self.note_trigger(&dlp.redacted_categories, emit);
                }
            }
        }
    }
}

/// Runs a complete native gateway turn (Prompt Shield + Egress DLP + DLP auto-rerouting +
/// OpenAI-compatible SSE streaming + Streamable HTTP MCP tool loop), invoking `emit` with
/// structured JSON event lines matching [`clarp_backend::gateway::GatewayInterpreter`].
pub fn run_gateway_turn(
    req: &GatewayTurnRequest,
    cancel: &AtomicBool,
    mut emit: impl FnMut(&Value),
) -> Result<GatewayTurnOutcome, String> {
    let base = req.base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err("gateway base_url is not configured".to_string());
    }
    let local = ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"];
    if !base.starts_with("https://") && !local.iter().any(|p| base.starts_with(p)) {
        return Err("gateway base_url must be https:// or a loopback http:// address".to_string());
    }

    let mut dlp = DlpTracker::new(&req.profile, req.dlp_fallback_profile.as_deref());
    let mut messages: Vec<Value> = Vec::new();
    let mut system_parts: Vec<String> = Vec::new();
    if let Some(sys) = req.system_prompt.as_deref().map(str::trim)
        && !sys.is_empty()
    {
        system_parts.push(sys.to_string());
    }
    if let Some(pol) = req.org_policy.as_ref() {
        let mandatory = pol.mandatory_instructions();
        if !mandatory.is_empty() {
            system_parts.push(mandatory);
        }
    }
    if !system_parts.is_empty() {
        messages.push(json!({"role": "system", "content": system_parts.join("\n\n")}));
    }

    emit(&json!({"type": "session", "id": format!("gw-{}", req.session)}));
    emit(&json!({"type": "model", "model": dlp.active_profile}));

    // Run Prompt Shield + Egress DLP on the inbound user prompt before the first upstream request.
    let shielded_user =
        dlp.shield_and_scrub(&req.session, &req.user_id, "internal", &req.prompt, 0, &mut emit);
    messages.push(json!({"role": "user", "content": shielded_user}));

    let catalog = ToolCatalog::discover(&req.mcp_servers, req.org_policy.as_ref());
    let agent = gateway_http_agent();
    let max_rounds = req.max_tool_rounds.max(1);
    let mut tool_calls_executed = 0usize;
    let mut total_in = 0u64;
    let mut total_out = 0u64;
    let mut final_reply = String::new();
    let mut rpc_seq = 10u64;

    for round in 0..max_rounds {
        if cancel.load(Ordering::Acquire) {
            return Err("gateway turn cancelled".to_string());
        }
        emit(&json!({"type": "activity", "activity": "thinking"}));
        dlp.scrub_messages(&mut messages, &mut emit);

        let result = stream_completion_round(
            &agent,
            base,
            req,
            &dlp.active_profile,
            &messages,
            &catalog.openai_tools,
            cancel,
            &mut emit,
        )?;
        total_in = total_in.saturating_add(result.tokens_in);
        total_out = total_out.saturating_add(result.tokens_out);

        if result.tool_calls.is_empty() {
            final_reply = result.content;
            break;
        }

        let assistant_calls: Vec<Value> = result
            .tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": "function",
                    "function": { "name": tc.name, "arguments": tc.arguments },
                })
            })
            .collect();
        messages.push(json!({
            "role": "assistant",
            "content": if result.content.is_empty() { Value::Null } else { json!(result.content) },
            "tool_calls": assistant_calls,
        }));

        for tc in result.tool_calls {
            if cancel.load(Ordering::Acquire) {
                return Err("gateway turn cancelled".to_string());
            }
            let parsed_args =
                serde_json::from_str::<Value>(&tc.arguments).unwrap_or_else(|_| json!({}));
            emit(&json!({
                "type": "tool_start",
                "id": tc.id,
                "name": tc.name,
                "input": parsed_args,
            }));
            rpc_seq += 1;
            let (raw_output, is_err) = match catalog.execute(
                &req.mcp_servers,
                req.org_policy.as_ref(),
                rpc_seq,
                &tc.name,
                parsed_args,
            ) {
                Ok(out) => {
                    tool_calls_executed += 1;
                    (out, false)
                }
                Err(err) => (err, true),
            };
            let safe_spool_out = scrub_egress(&raw_output).scrubbed;
            emit(&json!({
                "type": "tool_done",
                "id": tc.id,
                "output": safe_spool_out,
                "error": is_err,
            }));

            // Feed tool results back through Prompt Shield (untrusted external_peer framing)
            // and Egress DLP before the next upstream turn.
            let shielded_tool = dlp.shield_and_scrub(
                &req.session,
                &format!("mcp:{}", tc.name),
                "external_peer",
                &raw_output,
                rpc_seq,
                &mut emit,
            );
            messages.push(json!({
                "role": "tool",
                "tool_call_id": tc.id,
                "content": shielded_tool,
            }));
        }

        if round + 1 == max_rounds {
            return Err(format!(
                "gateway turn exceeded max tool rounds ({max_rounds})"
            ));
        }
    }

    if total_in > 0 || total_out > 0 {
        emit(&json!({ "type": "usage", "tokens_in": total_in, "tokens_out": total_out }));
    }
    emit(&json!({"type": "answered"}));

    Ok(GatewayTurnOutcome {
        final_reply,
        effective_profile: dlp.active_profile,
        dlp_rerouted: dlp.rerouted,
        dlp_rerouted_to: dlp.rerouted_to,
        dlp_categories: dlp.categories,
        tool_calls_executed,
        tokens_in: total_in,
        tokens_out: total_out,
    })
}

fn gateway_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(120)))
        .max_redirects(0)
        .http_status_as_error(false)
        .build()
        .into()
}

#[allow(clippy::too_many_arguments)]
fn stream_completion_round(
    agent: &ureq::Agent,
    base_url: &str,
    req: &GatewayTurnRequest,
    profile: &str,
    messages: &[Value],
    tools: &[Value],
    cancel: &AtomicBool,
    emit: &mut impl FnMut(&Value),
) -> Result<StreamRound, String> {
    let base_url = base_url.strip_suffix("/v1").unwrap_or(base_url);
    let url = format!("{base_url}/v1/chat/completions");
    let mut payload = json!({
        "model": profile,
        "stream": true,
        "stream_options": { "include_usage": true },
        "messages": messages,
    });
    // A tool result can change the destination between rounds. The current
    // destination, not the original selection, decides the supported payload.
    if req
        .profiles
        .iter()
        .any(|p| p.id == profile && p.supports_effort)
    {
        let effort = req
            .effort
            .as_deref()
            .filter(|effort| clarp_backend::gateway::EFFORTS.contains(effort))
            .unwrap_or("medium");
        payload["reasoning_effort"] = json!(effort);
    }
    if !tools.is_empty() {
        payload["tools"] = Value::Array(tools.to_vec());
    }
    let mut http_req = agent
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream")
        .header("X-Pod-User", &req.user_id)
        .header("X-Pod-Profile", profile)
        .header("X-Pod-Session", &req.session);
    if !req.api_key.trim().is_empty() {
        http_req = http_req.header("Authorization", &format!("Bearer {}", req.api_key.trim()));
    }
    let mut response = http_req
        .send_json(&payload)
        .map_err(|err| format!("gateway transport error: {err}"))?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if !(200..300).contains(&status) {
        let snippet = response
            .body_mut()
            .with_config()
            .limit(4096)
            .read_to_string()
            .unwrap_or_default();
        return Err(format!(
            "gateway upstream HTTP {status}: {}",
            scrub_egress(&snippet).scrubbed
        ));
    }
    if !content_type.contains("text/event-stream") && content_type.contains("application/json") {
        let body = response
            .body_mut()
            .with_config()
            .limit(4 * 1024 * 1024)
            .read_to_vec()
            .map_err(|err| format!("gateway JSON read error: {err}"))?;
        let val: Value = serde_json::from_slice(&body)
            .map_err(|err| format!("gateway invalid JSON: {err}"))?;
        return parse_non_streaming_completion(&val, emit);
    }

    let reader = std::io::BufReader::new(response.into_body().into_reader());
    let mut round = StreamRound::default();
    let mut pending_tools: BTreeMap<usize, AccumulatedToolCall> = BTreeMap::new();
    let mut saw_text = false;

    for line_res in reader.lines() {
        if cancel.load(Ordering::Acquire) {
            return Err("gateway turn cancelled".to_string());
        }
        let line = line_res.map_err(|err| format!("gateway stream read error: {err}"))?;
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let payload_str = data.trim();
        if payload_str.is_empty() {
            continue;
        }
        if payload_str == "[DONE]" {
            break;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(payload_str) else {
            continue;
        };
        if let Some(usage) = chunk.get("usage").and_then(Value::as_object) {
            if let Some(pt) = usage.get("prompt_tokens").and_then(Value::as_u64) {
                round.tokens_in = pt;
            }
            if let Some(ct) = usage.get("completion_tokens").and_then(Value::as_u64) {
                round.tokens_out = ct;
            }
        }
        let Some(delta) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("delta"))
        else {
            continue;
        };
        if let Some(text) = delta.get("content").and_then(Value::as_str)
            && !text.is_empty()
        {
            if !saw_text {
                saw_text = true;
                emit(&json!({"type": "activity", "activity": "responding"}));
            }
            round.content.push_str(text);
            emit(&json!({"type": "delta", "text": text}));
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (pos, call_delta) in calls.iter().enumerate() {
                let idx = call_delta
                    .get("index")
                    .and_then(Value::as_u64)
                    .map_or(pos, |n| n as usize);
                let entry = pending_tools.entry(idx).or_default();
                if let Some(id) = call_delta
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    entry.id = id.to_string();
                }
                if let Some(func) = call_delta.get("function") {
                    if let Some(name) = func
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        entry.name.push_str(name);
                    }
                    if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                        entry.arguments.push_str(args);
                    }
                }
            }
        }
    }

    for (idx, mut tc) in pending_tools {
        if tc.id.is_empty() {
            tc.id = format!("call_{idx}");
        }
        if !tc.name.is_empty() {
            round.tool_calls.push(tc);
        }
    }
    Ok(round)
}

fn parse_non_streaming_completion(
    val: &Value,
    emit: &mut impl FnMut(&Value),
) -> Result<StreamRound, String> {
    let mut round = StreamRound::default();
    if let Some(usage) = val.get("usage").and_then(Value::as_object) {
        round.tokens_in = usage.get("prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
        round.tokens_out = usage
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
    }
    let Some(msg) = val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("message"))
    else {
        return Ok(round);
    };
    if let Some(content) = msg.get("content").and_then(Value::as_str)
        && !content.is_empty()
    {
        emit(&json!({"type": "activity", "activity": "responding"}));
        round.content.push_str(content);
        emit(&json!({"type": "delta", "text": content}));
    }
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for (idx, call) in calls.iter().enumerate() {
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map_or_else(|| format!("call_{idx}"), str::to_owned);
            let name = call
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let arguments = call
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("{}")
                .to_string();
            if !name.is_empty() {
                round.tool_calls.push(AccumulatedToolCall { id, name, arguments });
            }
        }
    }
    Ok(round)
}

/// Executes a `ShimOrder` for an agent running on the native Rust `"gateway"` backend,
/// writing structured records to `order.spool` and notifying the agent actor via `notify`.
pub(crate) fn run_spool_turn(
    order: &ShimOrder,
    effective: &EffectiveGateway,
    bundle: Option<&PolicyBundle>,
    org_url: Option<&str>,
    clock: &Arc<dyn Clock + Send + Sync>,
    cancel: &AtomicBool,
    notify: &dyn Fn(Told),
) {
    let Some(payload) = std::fs::read(&order.stdin_file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .filter(|value| value["prompt"].is_string())
    else {
        notify(Told::Failed("invalid model request".into()));
        return;
    };
    let prompt = payload
        .get("prompt")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let session = payload
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or("gateway")
        .to_string();
    let requested_model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim();
    let requested_model = match effective.selection(clarp_backend::gateway::ID, requested_model) {
        Ok("") => "default",
        Ok(model) => model,
        Err(code) => {
            notify(Told::Failed(code.into()));
            return;
        }
    };
    let identity = payload
        .get("identity")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let user_id = bundle
        .map(|b| b.user_id.clone())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "local-user".to_string());
    let org_policy = bundle.map(EffectivePolicy::from_bundle);
    let mcp_servers = bundle
        .map(|b| GatewayMcpEndpoint::from_bundle(b, org_url, Some(&effective.api_key)))
        .unwrap_or_default();

    let req = GatewayTurnRequest {
        base_url: effective.base_url.clone(),
        api_key: effective.api_key.clone(),
        user_id,
        session: session.clone(),
        profile: requested_model.to_owned(),
        profiles: effective.profiles.clone(),
        effort: payload
            .get("effort")
            .and_then(Value::as_str)
            .map(str::to_owned),
        dlp_fallback_profile: effective.dlp_fallback_profile.clone(),
        system_prompt: identity,
        prompt,
        mcp_servers,
        org_policy,
        max_tool_rounds: DEFAULT_MAX_TOOL_ROUNDS,
    };

    let Ok(mut writer) = open_spool(&order.spool) else {
        notify(Told::Failed("could not open gateway turn spool".to_string()));
        return;
    };
    let now = || clock.now_ms();
    let _ = writer.append(&Record {
        t: now(),
        entry: Entry::Shim(ShimEvent::Session {
            id: format!("gw-{session}"),
        }),
    });
    let _ = writer.append(&Record {
        t: now(),
        entry: Entry::Shim(ShimEvent::Spawned {
            pid: std::process::id(),
        }),
    });
    notify(Told::SpoolChanged);

    let outcome = run_gateway_turn(&req, cancel, |event| {
        // Store the actual profile's restriction alongside the model event.
        // The selected profile on the agent can differ after DLP rerouting.
        let line = if effective.host_mode == crate::config::HostMode::Managed
            && event["type"] == "model"
        {
            let mut annotated = event.clone();
            let profile = event["model"].as_str().unwrap_or_default();
            annotated["managed_speech"] = json!(
                crate::voice::organization::permits_profile(effective, profile)
            );
            annotated.to_string()
        } else {
            event.to_string()
        };
        let _ = writer.append(&Record {
            t: now(),
            entry: Entry::Out(line),
        });
        notify(Told::SpoolChanged);
    });

    let exit_code = match outcome {
        Ok(_) => Some(0),
        Err(reason) => {
            let _ = writer.append(&Record {
                t: now(),
                entry: Entry::Out(json!({"type": "error", "reason": reason}).to_string()),
            });
            Some(1)
        }
    };
    let _ = writer.append(&Record {
        t: now(),
        entry: Entry::Shim(ShimEvent::Exited {
            code: exit_code,
            signal: if cancel.load(Ordering::Acquire) {
                Some(15)
            } else {
                None
            },
        }),
    });
    notify(Told::SpoolChanged);
    notify(Told::Gone);
}

fn open_spool(path: &Path) -> std::io::Result<SpoolWriter> {
    SpoolWriter::open(path)
}
