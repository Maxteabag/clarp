//! A temporary Host with just its own local alias and its revocable Org grant.
use super::{expect_json, text, Provider, ANSWER, QUESTION};
use axum::http::header;
use reqwest::{Client, RequestBuilder};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::time::{sleep, timeout};

pub struct Host(Child);
impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn start(org: &str, key: &str, grant: &str, alias: &str) -> Host {
    assert!(
        grant.starts_with("pod_ht_")
            && grant
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    );
    assert!(org.starts_with("http://127.0.0.1:"));
    fs::create_dir("member").unwrap();
    fs::create_dir("member/work").unwrap();
    fs::create_dir("member/config").unwrap();
    let mut config = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open("member/config/config.toml")
        .unwrap();
    writeln!(
        config,
        "[gateway]\nenabled=true\nmanaged_mode=true\nallow_raw_models=false"
    )
    .unwrap();
    writeln!(config, "base_url={org:?}\napi_key={grant:?}").unwrap();
    let process = Command::new("/opt/bin/clarp-host")
        .current_dir("member")
        .env_clear()
        .env("HOME", "/tmp/member")
        .env("PATH", "/usr/bin:/bin")
        .env("POD_HOST_MODE", "managed")
        .env("POD_ORG_URL", org)
        .env("POD_ORG_PUBLIC_KEY", key)
        .env("POD_ORG_TOKEN", grant)
        .env("CLARP_HOST_TOKEN", org_core::random_token_hex(24))
        .env("CLARP_HOST_TOKEN_ALIASES", alias)
        .env("CLARP_HEARTBEATS_DISABLED", "1")
        .args([
            "--listen",
            "127.0.0.1:19072",
            "--launcher",
            "direct",
            "--accounts",
            "none",
            "--shim",
            "/opt/bin/clarp-shim",
            "--data",
            "/tmp/member/data",
            "--run",
            "/tmp/member/run",
            "--speech-keys",
            "/tmp/member/config/config.toml",
            "--cwd",
            "/tmp/member/work",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    Host(process)
}

pub struct Phone {
    http: Client,
    url: String,
    token: String,
    session: String,
}

impl Phone {
    pub async fn pair(http: Client, assignment: &Value, host: &mut Host) -> Self {
        let url = text(assignment, "host_url");
        assert_eq!(url, "http://127.0.0.1:19072");
        let alias = text(assignment, "session_token");
        timeout(Duration::from_secs(35), async {
            loop {
                assert!(
                    host.0.try_wait().unwrap().is_none(),
                    "disposable Host exited"
                );
                if let Ok(response) = http
                    .get(format!("{url}/server-info"))
                    .bearer_auth(alias)
                    .send()
                    .await
                {
                    let info: Value = response.error_for_status().unwrap().json().await.unwrap();
                    if info["routing_profiles"][0]["label"] == "Europe" {
                        assert_eq!(info["host_mode"], "managed");
                        assert_eq!(info["routing_profiles"][0]["supports_effort"], false);
                        break;
                    }
                }
                sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("Host did not install the signed Org policy");

        let peers = expect_json(http.get(format!("{url}/peers")).bearer_auth(alias), 200).await;
        assert_eq!(peers, json!([]));
        let issue = expect_json(
            http.post(format!("{url}/pairing/issue"))
                .bearer_auth(alias)
                .json(&json!({"device_name":"Phone","scope":"full","url":url})),
            200,
        )
        .await;
        let pair = expect_json(
            http.post(format!("{url}/pairing/exchange"))
                .json(&json!({"code":issue["code"]})),
            201,
        )
        .await;
        assert_eq!(pair["device"]["scope"], "full");
        let token = text(&pair["device"], "token").to_owned();
        assert!(token != alias);
        let row = expect_json(
            http.post(format!("{url}/agents"))
                .bearer_auth(&token)
                .json(&json!({"name":"Voice","backend":"gateway","model":"europe"})),
            200,
        )
        .await;
        assert_eq!(row["agent"]["model_label"], "Europe");
        let phone = Self {
            http,
            url: url.to_owned(),
            token,
            session: text(&row, "session").to_owned(),
        };
        let snapshot = expect_json(phone.get("/agents/snapshot"), 200).await;
        let current = snapshot["agents"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["session"] == phone.session)
            .unwrap();
        assert_eq!(current["model_label"], "Europe");
        let profile = &current["voice_profile"];
        assert_eq!(
            profile["hearing"]["engines"][0]["id"],
            "organization:transcribe"
        );
        assert_eq!(profile["speech"]["provider"], "organization");
        assert_eq!(profile["speech"]["voice_id"], "pilot");
        phone
    }

    fn get(&self, path: &str) -> RequestBuilder {
        self.http
            .get(format!("{}{path}", self.url))
            .bearer_auth(&self.token)
    }

    fn transcription(&self, provider: &Provider, id: &str) -> RequestBuilder {
        self.http
            .post(format!("{}/transcribe", self.url))
            .bearer_auth(&self.token)
            .header(header::CONTENT_TYPE, "audio/wav")
            .header("X-Transcription-Session", &self.session)
            .header("X-Transcription-ID", id)
            .body(provider.wav.clone())
    }

    pub async fn expect_denied(&self, provider: &Provider) {
        let response = self
            .transcription(provider, "blocked")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 429);
    }

    pub async fn talk(&self, provider: &Provider) -> i64 {
        let transcribe = || self.transcription(provider, "spoken-once");
        let heard = expect_json(transcribe(), 200).await;
        assert_eq!(heard["text"], QUESTION);
        assert_eq!(heard["stt"]["effective_engine"], "organization:transcribe");
        assert_eq!(heard["herald_consumed"], false);
        assert_eq!(heard["cached"], false);
        let mut expected = heard.clone();
        expected["cached"] = json!(true);
        assert_eq!(expect_json(transcribe(), 200).await, expected);
        let trace = text(&heard, "trace_id");

        let message = json!({
            "session": self.session, "text": heard["text"], "trace_id": trace,
            "client_msg_id": "question", "input_kind": "voice", "synthesize_audio": true
        });
        let send = self
            .http
            .post(format!("{}/send", self.url))
            .bearer_auth(&self.token)
            .json(&message);
        let sent = expect_json(send, 200).await;
        assert_eq!(sent["ok"], true);
        assert_eq!(sent["session"], self.session);
        assert_eq!(sent["dispatch"], "gateway");
        assert_eq!(sent["trace_id"], trace);
        let path = timeout(Duration::from_secs(45), self.clip_path(trace))
            .await
            .unwrap_or_else(|_| panic!("missing audio after {:?}", provider.calls.lock().unwrap()));
        assert!(path.starts_with("/audio/") && !path.contains('?'));
        let anonymous = self
            .http
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap();
        assert_eq!(anonymous.status(), 401);
        let clip = self
            .get(&path)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        assert_eq!(clip.headers()[header::CONTENT_TYPE], "audio/mpeg");
        provider.decode_retained(&clip.bytes().await.unwrap())
    }

    async fn clip_path(&self, trace: &str) -> String {
        loop {
            let log = expect_json(
                self.get("/log")
                    .query(&[("session", self.session.as_str())]),
                200,
            )
            .await;
            let rows = log["turns"].as_array().unwrap();
            if let Some(i) = rows.iter().position(|row| row["id"] == "u-question") {
                assert_eq!(rows[i]["role"], "user");
                assert_eq!(rows[i]["trace_id"], trace);
                assert_eq!(rows[i]["text"], QUESTION);
                for reply in rows[i + 1..]
                    .iter()
                    .take_while(|r| r["role"] != "user")
                    .filter(|r| r["role"] == "assistant" && r["trace_id"] == trace)
                {
                    match reply["turn"]["status"].as_str() {
                        Some("completed") => {}
                        Some("failed" | "cancelled") => {
                            panic!("voice turn failed or was cancelled")
                        }
                        _ => continue,
                    }
                    assert_eq!(reply["text"], ANSWER);
                    let response = self
                        .get("/clips/message")
                        .query(&[
                            ("session", self.session.as_str()),
                            ("message_id", text(reply, "id")),
                        ])
                        .send()
                        .await
                        .unwrap();
                    if response.status() != 404 {
                        let body: Value =
                            response.error_for_status().unwrap().json().await.unwrap();
                        let clips = body["events"].as_array().unwrap();
                        if !clips.is_empty() {
                            assert_eq!(clips.len(), 1);
                            assert_eq!(clips[0]["session"], self.session);
                            assert_eq!(clips[0]["trace_id"], trace);
                            assert_eq!(clips[0]["type"], "audio");
                            return text(&clips[0], "url").to_owned();
                        }
                    }
                }
            }
            sleep(Duration::from_millis(100)).await;
        }
    }
}
