use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

pub const BRIDGE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct BridgeClient {
    base_url: String,
    token: String,
    http: reqwest::Client,
}

pub fn validate_room_id(room_id: &str) -> Result<&str, String> {
    if room_id.is_empty()
        || room_id.len() > 128
        || !room_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(
            "invalid room_id: must match ^[A-Za-z0-9_-]+$ and be at most 128 characters"
                .to_string(),
        );
    }
    Ok(room_id)
}

impl BridgeClient {
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> Result<Self, String> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("failed to build HTTP client: {e}"))?;
        let base_url = base_url.into().trim_end_matches('/').to_string();
        reqwest::Url::parse(&base_url).map_err(|e| format!("invalid base_url: {e}"))?;
        Ok(Self {
            base_url,
            token: token.into(),
            http,
        })
    }

    fn build_endpoint_url(&self, segments: &[&str]) -> Result<reqwest::Url, String> {
        let mut url =
            reqwest::Url::parse(&self.base_url).map_err(|e| format!("invalid base_url: {e}"))?;
        {
            let mut path_segments = url
                .path_segments_mut()
                .map_err(|_| "base_url cannot be a base".to_string())?;
            path_segments.pop_if_empty();
            for seg in segments {
                path_segments.push(seg);
            }
        }
        Ok(url)
    }

    pub fn tool_definitions() -> Value {
        json!([
            {
                "name": "room_list",
                "description": "List pod-org-host rooms visible to the authenticated caller.",
                "inputSchema": {
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }
            },
            {
                "name": "room_read",
                "description": "Read paginated message history from a pod-org-host room.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string", "description": "Target room ID" },
                        "after_seq": { "type": "integer", "default": 0 },
                        "limit": { "type": "integer", "default": 50 }
                    },
                    "required": ["room_id"]
                }
            },
            {
                "name": "room_send",
                "description": "Post a signed/attributed message to a pod-org-host room.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" },
                        "body": { "type": "string" },
                        "from_agent": { "type": "string" },
                        "mentions": { "type": "array", "items": { "type": "string" } },
                        "reply_to": { "type": "string" },
                        "hop_count": { "type": "integer", "default": 0 },
                        "artifacts": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["room_id", "body"]
                }
            },
            {
                "name": "artifact_search",
                "description": "Search shared org/group/private artifacts visible to the caller.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "scope": { "type": "string" },
                        "q": { "type": "string" }
                    }
                }
            },
            {
                "name": "artifact_publish",
                "description": "Publish a shared artifact into pod-org-host.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string" },
                        "summary": { "type": "string" },
                        "content_type": { "type": "string", "default": "text/markdown" },
                        "content": { "type": "string" },
                        "scope": { "type": "string", "default": "org" },
                        "source_room_id": { "type": "string" },
                        "source_agent": { "type": "string" }
                    },
                    "required": ["title", "content", "scope"]
                }
            }
        ])
    }

    pub async fn call_tool(&self, name: &str, args: &Value) -> Result<Value, String> {
        match name {
            "room_list" => {
                let url = self.build_endpoint_url(&["v1", "rooms"])?;
                self.send_request(self.http.get(url)).await
            }
            "room_read" => {
                let raw_room_id = args
                    .get("room_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "room_read requires 'room_id'".to_string())?;
                let room_id = validate_room_id(raw_room_id)?;
                let after_seq = args.get("after_seq").and_then(Value::as_i64).unwrap_or(0);
                let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(50);
                let url = self.build_endpoint_url(&["v1", "rooms", room_id, "history"])?;
                let req = self
                    .http
                    .get(url)
                    .query(&[("after_seq", after_seq), ("limit", limit)]);
                self.send_request(req).await
            }
            "room_send" => {
                let raw_room_id = args
                    .get("room_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "room_send requires 'room_id'".to_string())?;
                let room_id = validate_room_id(raw_room_id)?;
                let body = args
                    .get("body")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "room_send requires 'body'".to_string())?;
                let payload = json!({
                    "body": body,
                    "from_agent": args.get("from_agent").cloned().unwrap_or(Value::Null),
                    "mentions": args.get("mentions").cloned().unwrap_or_else(|| json!([])),
                    "reply_to": args.get("reply_to").cloned().unwrap_or(Value::Null),
                    "hop_count": args.get("hop_count").and_then(Value::as_i64).unwrap_or(0),
                    "artifacts": args.get("artifacts").cloned().unwrap_or_else(|| json!([])),
                });
                let url = self.build_endpoint_url(&["v1", "rooms", room_id, "messages"])?;
                self.send_request(self.http.post(url).json(&payload)).await
            }
            "artifact_search" => {
                let url = self.build_endpoint_url(&["v1", "artifacts"])?;
                let mut query: Vec<(&str, &str)> = Vec::new();
                if let Some(scope) = args.get("scope").and_then(Value::as_str) {
                    if !scope.is_empty() {
                        query.push(("scope", scope));
                    }
                }
                if let Some(q) = args.get("q").and_then(Value::as_str) {
                    if !q.is_empty() {
                        query.push(("q", q));
                    }
                }
                self.send_request(self.http.get(url).query(&query)).await
            }
            "artifact_publish" => {
                let title = args
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| "artifact_publish requires 'title'".to_string())?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "artifact_publish requires 'content'".to_string())?;
                let scope = args
                    .get("scope")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("org");
                let summary = args
                    .get("summary")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let content_type = args
                    .get("content_type")
                    .and_then(Value::as_str)
                    .unwrap_or("text/markdown");
                let payload = json!({
                    "title": title,
                    "summary": summary,
                    "content_type": content_type,
                    "content": content,
                    "scope": scope,
                    "source_room_id": args.get("source_room_id").cloned().unwrap_or(Value::Null),
                    "source_agent": args.get("source_agent").cloned().unwrap_or(Value::Null),
                });
                let url = self.build_endpoint_url(&["v1", "artifacts"])?;
                self.send_request(self.http.post(url).json(&payload)).await
            }
            other => Err(format!("unknown tool: {other}")),
        }
    }

    async fn send_request(&self, builder: reqwest::RequestBuilder) -> Result<Value, String> {
        let req = if self.token.is_empty() {
            builder
        } else {
            builder.bearer_auth(&self.token)
        };
        let resp = req
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| format!("failed to read HTTP response: {e}"))?;
        if !status.is_success() {
            return Err(format!("pod-org-host returned HTTP {status}: {text}"));
        }
        serde_json::from_str(&text)
            .map_err(|e| format!("invalid JSON from pod-org-host: {e} (body: {text})"))
    }
}

#[derive(Debug, Deserialize)]
struct JsonRpcReq {
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResp {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

impl JsonRpcResp {
    fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Value, code: i64, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(json!({ "code": code, "message": message.into() })),
        }
    }
}

pub async fn handle_rpc_line(line: &str, client: &BridgeClient) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let req: JsonRpcReq = match serde_json::from_str(trimmed) {
        Ok(r) => r,
        Err(e) => {
            let resp = JsonRpcResp::err(Value::Null, -32700, format!("parse error: {e}"));
            return serde_json::to_string(&resp).ok();
        }
    };

    // JSON-RPC notifications (no id) require no response.
    let id = req.id?;

    let resp = match req.method.as_str() {
        "initialize" => JsonRpcResp::ok(
            id,
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "pod-bridge-mcp",
                    "version": BRIDGE_VERSION
                }
            }),
        ),
        "ping" => JsonRpcResp::ok(id, json!({})),
        "tools/list" => JsonRpcResp::ok(
            id,
            json!({
                "tools": BridgeClient::tool_definitions()
            }),
        ),
        "tools/call" => {
            let Some(name) = req.params.get("name").and_then(Value::as_str) else {
                let err = JsonRpcResp::err(id, -32602, "missing params.name");
                return serde_json::to_string(&err).ok();
            };
            let args = req
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match client.call_tool(name, &args).await {
                Ok(data) => {
                    let text = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
                    JsonRpcResp::ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }),
                    )
                }
                Err(msg) => JsonRpcResp::ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": msg }],
                        "isError": true
                    }),
                ),
            }
        }
        other => JsonRpcResp::err(id, -32601, format!("method not found: {other}")),
    };

    serde_json::to_string(&resp).ok()
}

pub async fn run_stdio<R, W>(
    mut reader: R,
    mut writer: W,
    client: &BridgeClient,
) -> std::io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        if let Some(reply) = handle_rpc_line(&line, client).await {
            writer.write_all(reply.as_bytes()).await?;
            writer.write_all(b"\n").await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, Query};
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use axum::{Json, Router};
    use std::collections::HashMap;
    use std::io::Cursor;

    async fn spawn_mock_org_host() -> String {
        let app = Router::new()
            .route(
                "/v1/rooms",
                get(|headers: HeaderMap| async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        != Some("Bearer bridge-test-token")
                    {
                        return (StatusCode::UNAUTHORIZED, Json(json!({"error": "unauth"})));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({"rooms": [{"room_id": "room_1", "name": "eng"}]})),
                    )
                }),
            )
            .route(
                "/v1/rooms/{id}/history",
                get(
                    |Path(id): Path<String>, Query(q): Query<HashMap<String, String>>| async move {
                        Json(json!({
                            "room_id": id,
                            "after_seq": q.get("after_seq").cloned().unwrap_or_default(),
                            "messages": [{"seq": 2, "body": "hello from mock"}]
                        }))
                    },
                ),
            )
            .route(
                "/v1/rooms/{id}/messages",
                axum::routing::post(
                    |Path(id): Path<String>, Json(body): Json<Value>| async move {
                        (
                            StatusCode::CREATED,
                            Json(json!({
                                "id": "msg_99",
                                "room_id": id,
                                "body": body["body"],
                                "seq": 3
                            })),
                        )
                    },
                ),
            )
            .route(
                "/v1/artifacts",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    Json(json!({
                        "artifacts": [{"artifact_id": "art_1", "title": "Q4 Plan"}],
                        "query": q.get("q").cloned().unwrap_or_default(),
                        "scope": q.get("scope").cloned().unwrap_or_default()
                    }))
                })
                .post(|Json(body): Json<Value>| async move {
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "artifact_id": "art_new",
                            "title": body["title"],
                            "scope": body["scope"]
                        })),
                    )
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn stdio_jsonrpc_dispatches_all_five_bridge_tools() {
        let base_url = spawn_mock_org_host().await;
        let client = BridgeClient::new(base_url, "bridge-test-token").expect("client");

        let input_lines = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string(),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string(),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}).to_string(),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"room_list","arguments":{}}}).to_string(),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"room_read","arguments":{"room_id":"room_1","after_seq":1,"limit":10}}}).to_string(),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"room_send","arguments":{"room_id":"room_1","body":"hi from bridge"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"artifact_search","arguments":{"scope":"org","q":"Q4"}}}).to_string(),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"artifact_publish","arguments":{"title":"Spec","summary":"S","content":"# Hello","scope":"org"}}}).to_string(),
        ]
        .join("\n")
            + "\n";

        let reader = Cursor::new(input_lines.into_bytes());
        let mut output = Vec::new();
        run_stdio(reader, &mut output, &client)
            .await
            .expect("run_stdio");

        let out_str = String::from_utf8(output).expect("utf8");
        let responses: Vec<Value> = out_str
            .lines()
            .map(|l| serde_json::from_str(l).expect("json line"))
            .collect();

        // 7 responses (notification produced no reply).
        assert_eq!(responses.len(), 7);
        assert_eq!(
            responses[0]["result"]["serverInfo"]["name"],
            json!("pod-bridge-mcp")
        );
        let tools = responses[1]["result"]["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), 5);

        // room_list
        assert_eq!(responses[2]["result"]["isError"], json!(false));
        assert!(responses[2]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("room_1"));

        // room_read
        assert!(responses[3]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("hello from mock"));

        // room_send
        assert!(responses[4]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("hi from bridge"));

        // artifact_search
        assert!(responses[5]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Q4 Plan"));

        // artifact_publish
        assert!(responses[6]["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("art_new"));
    }

    #[tokio::test]
    async fn p1_8_rejects_room_id_path_traversal_and_special_chars() {
        let base_url = spawn_mock_org_host().await;
        let client = BridgeClient::new(base_url, "bridge-test-token").expect("client");

        let bad_ids = [
            "../audit",
            "room_1/../../users",
            "room_1#fragment",
            "room_1?extra=1",
            "%2e%2e",
            "..",
            ".",
            "room 1",
            "room/nested",
            "room\\back",
        ];

        for bad_id in bad_ids {
            let err_read = client
                .call_tool("room_read", &json!({"room_id": bad_id}))
                .await
                .expect_err("expected room_read to reject invalid room_id");
            assert!(
                err_read.contains("invalid room_id"),
                "unexpected error for {bad_id}: {err_read}"
            );

            let err_send = client
                .call_tool("room_send", &json!({"room_id": bad_id, "body": "hi"}))
                .await
                .expect_err("expected room_send to reject invalid room_id");
            assert!(
                err_send.contains("invalid room_id"),
                "unexpected error for {bad_id}: {err_send}"
            );
        }

        // Valid room_id with alphanumerics, underscore, hyphen succeeds.
        let ok = client
            .call_tool("room_read", &json!({"room_id": "room_1-abc_XYZ"}))
            .await
            .expect("valid room_id should succeed");
        assert_eq!(ok["room_id"], json!("room_1-abc_XYZ"));
    }
}
