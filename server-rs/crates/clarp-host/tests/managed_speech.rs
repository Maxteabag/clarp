//! Public Host chat, with one loopback organization and no personal credentials.
//! Requires clarp-shim beside clarp-host and ffmpeg for the audio fixtures.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "host/sealed.rs"]
#[allow(unused_imports)]
mod sealed;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::{Router, routing::post};
use http::{HeaderMap, StatusCode, Uri};
use serde_json::{Value, json};

const HOST: &str = "Bearer synthetic-device";
const ORG: &str = "Bearer synthetic-user";

#[derive(Clone)]
struct Organization {
    status: Arc<AtomicU16>,
    wav: Bytes,
    mp3: Bytes,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
}

async fn respond(
    State(org): State<Organization>,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path();
    let payload = serde_json::from_slice::<Value>(&body).unwrap_or_default();
    org.requests
        .lock()
        .unwrap()
        .push((path.to_owned(), payload));
    assert_eq!(headers["authorization"], ORG);
    let status = StatusCode::from_u16(org.status.load(Ordering::SeqCst)).unwrap();
    if path.starts_with("/v1/audio/") && status != StatusCode::OK {
        return (
            status,
            [("location", "/unexpected")],
            "private upstream failure",
        )
            .into_response();
    }
    match path {
        "/v1/audio/transcriptions" => {
            assert_eq!(headers["content-type"], "audio/wav");
            assert_eq!(body, org.wav);
            axum::Json(json!({"text":"What is next?"})).into_response()
        }
        "/v1/chat/completions" => {
            let stream = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"<speak>The next\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\" step is ready.</speak>\"}}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":5}}\n\n",
                "data: [DONE]\n\n"
            );
            let stream = if body.windows(5).any(|w| w == b"plain") {
                stream.replace("<speak>", "").replace("</speak>", "")
            } else {
                stream.replace("</speak>", "</speak> Screen only.")
            };
            ([("content-type", "text/event-stream")], stream).into_response()
        }
        "/v1/audio/speech" => ([("content-type", "audio/mpeg")], org.mp3).into_response(),
        _ => StatusCode::NOT_FOUND.into_response(),
    }
}

struct Place(PathBuf);

impl Drop for Place {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Place {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("managed-speech-{}", std::process::id()));
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let place = Place(root);
        for dir in ["home", "work", "tmp", "user-run"] {
            fs::create_dir(place.0.join(dir)).unwrap();
        }
        place
    }

    fn convert(&self, args: &[&str]) {
        let status = clarp_sealed::command("ffmpeg", sealed::sealed(&[], &self.0, &[]))
            .current_dir(&self.0)
            .args(["-nostdin", "-loglevel", "error", "-xerror"])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn fixtures(&self) -> Organization {
        self.convert(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=0.3",
            "-ar",
            "16000",
            "in.wav",
        ]);
        self.convert(&["-i", "in.wav", "-codec:a", "libmp3lame", "reply.mp3"]);
        Organization {
            status: Arc::new(AtomicU16::new(200)),
            wav: fs::read(self.0.join("in.wav")).unwrap().into(),
            mp3: fs::read(self.0.join("reply.mp3")).unwrap().into(),
            requests: Default::default(),
        }
    }

    fn start(&self, origin: &str) -> Host {
        let settings = self.0.join("synthetic.toml");
        fs::write(&settings, format!(r#"
[gateway]
enabled = true
managed_mode = true
base_url = "{origin}"
api_key = "synthetic-user"
profiles = [{{id="europe", label="Europe", default=true}}, {{id="local", label="Local", local_only=true}}]
"#)).unwrap();
        let bin = Path::new(env!("CARGO_BIN_EXE_clarp-host"));
        let shim = bin.with_file_name("clarp-shim");
        assert!(shim.is_file(), "build clarp-shim first");
        let child = clarp_sealed::command(bin, sealed::sealed(&[], &self.0, &[]))
            .current_dir(&self.0)
            .env("CLARP_HOST_TOKEN", "synthetic-device")
            .env("CLARP_HEARTBEATS_DISABLED", "1")
            .arg("--shim")
            .arg(shim)
            .args([
                "--launcher",
                "direct",
                "--listen",
                "127.0.0.1:0",
                "--accounts",
                "none",
            ])
            .arg("--network-down-file")
            .arg(self.0.join("offline"))
            .arg("--data")
            .arg(self.0.join("data"))
            .arg("--run")
            .arg(self.0.join("run"))
            .arg("--cwd")
            .arg(self.0.join("work"))
            .arg("--speech-keys")
            .arg(settings)
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let client = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(10)))
            .build()
            .into();
        let mut host = Host {
            child,
            client,
            url: String::new(),
        };
        let mut log = BufReader::new(host.child.stderr.take().unwrap()).lines();
        for line in log.by_ref() {
            let line = line.unwrap();
            if let Some(addr) = line.strip_prefix("clarp-host listens on ") {
                assert!(addr.starts_with("127.0.0.1:"));
                host.url = format!("http://{addr}");
                break;
            }
            eprintln!("{line}");
        }
        assert!(!host.url.is_empty());
        std::thread::spawn(move || {
            for line in log.map_while(Result::ok) {
                eprintln!("{line}");
            }
        });
        assert_eq!(host.get("/peers"), json!([]));
        host
    }
}

struct Host {
    child: Child,
    client: ureq::Agent,
    url: String,
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Reply = http::Response<ureq::Body>;

fn read(mut response: Reply) -> Value {
    let status = response.status();
    let value: Value = response.body_mut().read_json().unwrap();
    assert!(status.is_success(), "{status} {value}");
    value
}

impl Host {
    fn fetch(&self, path: &str, auth: &str) -> Reply {
        self.client
            .get(format!("{}{path}", self.url))
            .header("Authorization", auth)
            .call()
            .unwrap()
    }

    fn get(&self, path: &str) -> Value {
        read(self.fetch(path, HOST))
    }

    fn post(&self, path: &str, body: Value) -> Value {
        read(
            self.client
                .post(format!("{}{path}", self.url))
                .header("Authorization", HOST)
                .send_json(body)
                .unwrap(),
        )
    }

    fn agent(&self, name: &str, model: &str) -> String {
        let result = self.post(
            "/agents",
            json!({"name":name,"backend":"gateway","model":model}),
        );
        result["session"].as_str().unwrap().to_owned()
    }

    fn transcribe(&self, session: &str, job: &str, audio: &[u8]) -> Reply {
        self.client
            .post(format!("{}/transcribe", self.url))
            .header("Authorization", HOST)
            .header("Content-Type", "audio/wav")
            .header("X-Transcription-Session", session)
            .header("X-Transcription-ID", job)
            .send(audio)
            .unwrap()
    }

    fn answer(&self, session: &str, id: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let log = self.get(&format!("/log?session={session}&limit=200"));
            let rows = log["turns"].as_array().unwrap();
            if let Some(i) = rows.iter().position(|row| row["id"] == format!("u-{id}"))
                && let Some(row) = rows[i + 1..]
                    .iter()
                    .find(|row| row["role"] == "assistant" && row["turn"]["status"] == "completed")
            {
                assert!(
                    row["text"]
                        .as_str()
                        .unwrap()
                        .contains("The next step is ready.")
                );
                return row["id"].as_str().unwrap().to_owned();
            }
            assert!(
                Instant::now() < deadline,
                "missing assistant reply {rows:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn clip(&self, session: &str, id: &str) -> String {
        let path = format!("/clips/message?session={session}&message_id={id}");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let response = self.fetch(&path, HOST);
            if response.status() != StatusCode::NOT_FOUND {
                let events = read(response);
                assert_eq!(events["events"].as_array().unwrap().len(), 1);
                let url = events["events"][0]["url"].as_str().unwrap();
                assert!(url.starts_with("/audio/"));
                return url.to_owned();
            }
            assert!(Instant::now() < deadline, "no retained speech for {id}");
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_chat_round_trip() {
    let place = Place::new();
    let org = place.fixtures();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .fallback(post(respond))
        .with_state(org.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let host = place.start(&origin);
    let session = host.agent("Echo", "europe");
    let snapshot = host.get("/agents/snapshot");
    let row = snapshot["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session"] == session)
        .unwrap();
    let profile = &row["voice_profile"];
    assert_eq!(profile["speech"]["provider"], "organization");
    assert_eq!(profile["speech"]["voice_id"], "pilot");
    assert_eq!(profile["speech"]["silent_reason"], Value::Null);
    assert_eq!(
        profile["hearing"]["engines"][0]["id"],
        "organization:transcribe"
    );
    assert!(!snapshot.to_string().contains("synthetic-user"));
    let heard = read(host.transcribe(&session, "clip-1", &org.wav));
    let caps = host.get("/transcription-capabilities");
    assert_eq!(caps["available"], true);
    assert_eq!(caps["engine"], "organization:transcribe");
    assert_eq!(heard["stt"]["effective_engine"], caps["engine"]);
    assert_eq!(heard["text"], "What is next?");
    assert_eq!(heard["herald_consumed"], false);
    assert_eq!(
        read(host.transcribe(&session, "clip-1", &org.wav))["cached"],
        true
    );
    host.post(
        "/send",
        json!({
            "session": session, "text": heard["text"], "client_msg_id": "voice-1",
            "trace_id": heard["trace_id"], "input_kind":"voice", "synthesize_audio":true
        }),
    );
    let id = host.answer(&session, "voice-1");
    let path = host.clip(&session, &id);
    assert_eq!(
        host.fetch(&path, "Bearer unrelated").status(),
        StatusCode::UNAUTHORIZED
    );
    let mut audio = host.fetch(&path, HOST);
    assert_eq!(audio.status(), StatusCode::OK);
    assert_eq!(audio.headers()["content-type"], "audio/mpeg");
    let bytes = audio.body_mut().read_to_vec().unwrap();
    assert_eq!(bytes, org.mp3);
    fs::write(place.0.join("fetched.mp3"), bytes).unwrap();
    place.convert(&["-i", "fetched.mp3", "-f", "null", "-"]);

    let requests = org.requests.lock().unwrap().clone();
    assert_eq!(
        requests.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(),
        [
            "/v1/audio/transcriptions",
            "/v1/chat/completions",
            "/v1/audio/speech"
        ]
    );
    let chat = &requests[1].1;
    assert_eq!(chat["model"], "europe");
    assert_eq!(chat["stream"], true);
    assert_eq!(chat["stream_options"]["include_usage"], true);
    assert!(chat["messages"].to_string().contains("What is next?"));
    assert_eq!(
        requests[2].1,
        json!({
            "input":"The next step is ready.", "voice":"pilot", "model":"pilot-voice", "response_format":"mp3"
        })
    );
    let issued = host.post(
        "/pairing/issue",
        json!({
            "scope":"limited", "device_name":"Test", "url": host.url
        }),
    );
    let paired = read(
        host.client
            .post(format!("{}/pairing/exchange", host.url))
            .send_json(json!({"code":issued["code"]}))
            .unwrap(),
    );
    let limited = format!("Bearer {}", paired["device"]["token"].as_str().unwrap());
    let refused = host
        .client
        .post(format!("{}/send", host.url))
        .header("Authorization", limited.as_str())
        .send_json(json!({"session":session, "text":"limited", "synthesize_audio":true}))
        .unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let local = host.agent("Private", "local");
    assert_eq!(
        host.transcribe(&local, "private", &org.wav).status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        host.transcribe("missing", "unknown", &org.wav).status(),
        StatusCode::NOT_FOUND
    );
    let restricted = host
        .client
        .post(format!("{}/transcribe", host.url))
        .header("Authorization", HOST)
        .header("Content-Type", "audio/wav")
        .header("X-Transcription-Session", &session)
        .header("X-Clarp-Turn", "synthetic")
        .send(org.wav.as_ref())
        .unwrap();
    assert!(restricted.status().is_client_error());
    assert_eq!(org.requests.lock().unwrap().len(), 3);

    for (status, expected) in [(402, 402), (403, 403), (429, 429), (307, 502)] {
        org.status.store(status, Ordering::SeqCst);
        let mut refused = host.transcribe(&session, &format!("denied-{status}"), &org.wav);
        assert_eq!(refused.status().as_u16(), expected);
        assert!(
            !refused
                .body_mut()
                .read_to_string()
                .unwrap()
                .contains("private upstream")
        );
    }
    assert_eq!(org.requests.lock().unwrap().len(), 7);
    // A denied synthesis keeps the text. An opted-out send and a local
    // session cannot generate even when the reply explicitly marks speech.
    org.status.store(402, Ordering::SeqCst);
    let send = |session: &str, id: &str, speak: bool| {
        host.post(
            "/send",
            json!({
                "session": session, "text": id, "client_msg_id": id, "synthesize_audio":speak
            }),
        );
        host.answer(session, id)
    };
    let denied = send(&session, "denied", true);
    let deadline = Instant::now() + Duration::from_secs(15);
    while org.requests.lock().unwrap().len() < 9 {
        assert!(Instant::now() < deadline, "missing synthesis attempt");
        std::thread::sleep(Duration::from_millis(25));
    }
    let silent = send(&session, "silent", false);
    let private = send(&local, "private", true);
    org.status.store(200, Ordering::SeqCst);
    let selected = host.get("/tts/providers");
    host.post(
        "/tts/providers",
        json!({"provider":"none", "fallback":"none"}),
    );
    let muted = send(&session, "muted", true);
    assert_eq!(host.get("/tts/providers")["provider"], "none");
    host.post(
        "/tts/providers",
        json!({
            "provider":selected["provider"], "fallback":selected["fallback"]
        }),
    );
    let plain = send(&session, "plain", true);
    let plain_path = host.clip(&session, &plain);
    assert_eq!(
        host.fetch(&plain_path, HOST)
            .body_mut()
            .read_to_vec()
            .unwrap(),
        org.mp3
    );
    for (target, id) in [
        (&session, denied),
        (&session, silent),
        (&session, muted),
        (&local, private),
    ] {
        let path = format!("/clips/message?session={target}&message_id={id}");
        assert_eq!(host.fetch(&path, HOST).status(), StatusCode::NOT_FOUND);
    }
    let requests = org.requests.lock().unwrap();
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.0 == "/v1/audio/speech")
            .count(),
        3
    );
    assert_eq!(requests.last().unwrap().1, requests[2].1);
    server.abort();
}
