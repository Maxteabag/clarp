//! One short-lived Streamable HTTP session per operation. Keep the bearer
//! inside the broker, never pass it to a backend or return the raw envelope.
use super::*;
use crate::net::{bytes, Network};
use reqwest::{header::HeaderValue, Client};

pub const MODERN: &str = "2026-07-28";

fn metadata() -> Value {
    json!({"io.modelcontextprotocol/protocolVersion": MODERN,
           "io.modelcontextprotocol/clientInfo": {"name":"Pod","version":"1"},
           "io.modelcontextprotocol/clientCapabilities": {}})
}

pub fn probe() -> Value {
    json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":metadata()}})
}

const VERSION: &str = "2025-11-25";
pub fn initialize() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
 "protocolVersion":VERSION,"capabilities":{},"clientInfo":{"name":"Pod","version":"1"}}})
}

pub struct Session<'a> {
    client: Client,
    grant: &'a Grant,
    session: Option<HeaderValue>,
    version: String,
    first_page: Option<Value>,
}
impl<'a> Session<'a> {
    pub async fn discover(net: Network, grant: &'a Grant) -> Result<(Self, Vec<Value>)> {
        let mut rpc = Self::open(net, grant).await?;
        let tools = rpc.list().await?;
        Ok((rpc, tools))
    }
    async fn open(net: Network, grant: &'a Grant) -> Result<Self> {
        let mut s = Self {
            client: net.client(&grant.resource).await?,
            grant,
            session: None,
            version: MODERN.into(),
            first_page: None,
        };
        // Probe only a safe operation. Never use a write for negotiation.
        let first = s.send(probe()).await?;
        if !first.is_null() {
            s.first_page = Some(first);
            return Ok(s);
        }
        s.version = VERSION.into();
        let init = s.send(initialize()).await?;
        let version = init["protocolVersion"].as_str().ok_or(Error::Upstream)?;
        if !matches!(version, "2025-03-26" | "2025-06-18" | "2025-11-25") {
            return Err(Error::Upstream);
        }
        s.version = version.into();
        s.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await?;
        Ok(s)
    }
    async fn send(&mut self, mut body: Value) -> Result<Value> {
        if self.version == MODERN {
            body["params"]["_meta"] = metadata();
        }
        let mut req = self
            .client
            .post(&self.grant.resource)
            .bearer_auth(&self.grant.access)
            .header("Accept", "application/json, text/event-stream")
            .json(&body);
        if body["method"] != "initialize" {
            req = req.header("MCP-Protocol-Version", &self.version);
        }
        if self.version == MODERN {
            req = req.header("Mcp-Method", body["method"].as_str().ok_or(Error::Invalid)?);
            if let Some(name) = body["params"]["name"].as_str() {
                req = req.header("Mcp-Name", name);
            }
        }
        if let Some(s) = &self.session {
            req = req.header("Mcp-Session-Id", s);
        }
        let response = req.send().await?;
        if response.status() == 401 {
            return Err(Error::Reconnect);
        }
        if response.status() == 400
            && self.version == MODERN
            && body["method"] == "tools/list"
            && body["id"] == 2
        {
            let mut r = response;
            let mut data = Vec::new();
            while let Some(chunk) = r.chunk().await? {
                if data.len() + chunk.len() > 65536 {
                    return Err(Error::Upstream);
                }
                data.extend_from_slice(&chunk);
            }
            if serde_json::from_slice::<Value>(&data).is_ok_and(|v| {
                v["error"]["data"].get("supported").is_some()
                    || v["error"]["code"]
                        .as_i64()
                        .is_some_and(|c| (-32099..=-32000).contains(&c))
            }) {
                return Err(Error::Upstream);
            }
            return Ok(Value::Null);
        }
        if !response.status().is_success() {
            return Err(Error::Upstream);
        }
        if body["method"] == "initialize" {
            self.session = response.headers().get("Mcp-Session-Id").cloned();
        }
        let Some(id) = body.get("id") else {
            return Ok(Value::Null);
        };
        let sse = response
            .headers()
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|s| s.starts_with("text/event-stream"));
        let msg = if sse {
            event(response, id).await?
        } else {
            serde_json::from_slice(&bytes(response).await?).map_err(|_| Error::Upstream)?
        };
        if msg["jsonrpc"] != "2.0"
            || msg["id"] != *id
            || msg.get("error").is_some()
            || !msg["result"].is_object()
        {
            return Err(Error::Upstream);
        }
        let result = msg["result"].clone();
        // A server reflecting an Authorization header must never turn it into tool output.
        let rendered = serde_json::to_string(&result)?;
        if rendered.contains(&self.grant.access) {
            return Err(Error::Upstream);
        }
        if body["method"] == "tools/call"
            && (result.get("approval_id").is_some() || result.get("status").is_some())
        {
            return Err(Error::Upstream);
        }
        Ok(result)
    }
    pub async fn list(&mut self) -> Result<Vec<Value>> {
        let mut params = json!({});
        let mut tools = Vec::new();
        let mut names = std::collections::HashSet::new();
        for page in 0..64 {
            let result = if let Some(first) = self.first_page.take() {
                first
            } else {
                self.send(
                    json!({"jsonrpc":"2.0","id":2+page,"method":"tools/list","params":params}),
                )
                .await?
            };
            for tool in result["tools"].as_array().ok_or(Error::Upstream)? {
                let name = tool["name"]
                    .as_str()
                    .filter(|s| valid_id(s))
                    .ok_or(Error::Upstream)?;
                if !names.insert(name.to_owned()) {
                    return Err(Error::Upstream);
                }
                tools.push(tool.clone());
            }
            match result["nextCursor"].as_str() {
                None => return Ok(tools),
                Some(next) => params = json!({"cursor":next}),
            }
        }
        Err(Error::Upstream)
    }
    pub async fn call(&mut self, name: &str, args: &Value) -> Result<Value> {
        self.send(json!({"jsonrpc":"2.0","id":100,"method":"tools/call","params":{"name":name,"arguments":args}})).await
    }
}

async fn event(mut r: reqwest::Response, id: &Value) -> Result<Value> {
    let mut buf = Vec::new();
    let mut size = 0;
    let mut data = String::new();
    while let Some(chunk) = r.chunk().await? {
        size += chunk.len();
        if size > 1_048_576 {
            return Err(Error::Upstream);
        }
        buf.extend_from_slice(&chunk);
        let mut offset = 0;
        for (idx, b) in buf.iter().enumerate() {
            if *b != b'\n' {
                continue;
            }
            let line = std::str::from_utf8(&buf[offset..idx])
                .map_err(|_| Error::Upstream)?
                .trim_end_matches('\r');
            offset = idx + 1;
            if let Some(value) = line.strip_prefix("data:") {
                data.push_str(value);
                data.push('\n');
            } else if line.is_empty() && !data.is_empty() {
                let msg: Value = serde_json::from_str(&data).map_err(|_| Error::Upstream)?;
                if msg.get("id") == Some(id) {
                    return Ok(msg);
                }
                data.clear();
            }
        }
        buf.drain(..offset);
    }
    Err(Error::Upstream)
}

// Best effort even on denied calls, pagination errors or cancelled requests.
// Terminate only sessions assigned by a legacy resource.
impl Drop for Session<'_> {
    fn drop(&mut self) {
        if let Some(sid) = self.session.take() {
            let request = self
                .client
                .delete(&self.grant.resource)
                .bearer_auth(&self.grant.access)
                .header("MCP-Protocol-Version", &self.version)
                .header("Mcp-Session-Id", sid);
            tokio::spawn(async move {
                let _ = request.send().await;
            });
        }
    }
}
