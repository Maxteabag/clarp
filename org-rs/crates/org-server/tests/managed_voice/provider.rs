//! Real Norwegian WAV in, real spoken MP3 out. Only the external model calls
//! are substituted. A wrong input or model cannot earn the scripted answer.
use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    fs,
    process::Command,
    sync::{Arc, Mutex},
};

pub const QUESTION: &str = "Hva skal vi gjøre nå?";
pub const ANSWER: &str = "Vi skal lese sammen.";
// The mock service has a minimum bill. The gateway must use the reported
// units even if the text alone would suggest a different charge.
pub const BILLED_CHARS: i64 = 24;

#[derive(Clone)]
pub struct Provider {
    pub wav: Bytes,
    pub duration_ms: i64,
    pub calls: Arc<Mutex<Vec<&'static str>>>,
    pub mp3: Bytes,
    token: String,
}

fn synthesize(text: &str, path: &str) {
    let status = Command::new("/usr/bin/espeak-ng")
        .args(["-v", "nb", "-w", path, text])
        .status()
        .unwrap();
    assert!(status.success());
}

fn convert(path: &str, output: &[&str]) -> Vec<u8> {
    let result = Command::new("/usr/bin/ffmpeg")
        .args(["-nostdin", "-v", "error", "-xerror", "-i", path, "-ac", "1"])
        .args(output)
        .arg("pipe:1")
        .output()
        .unwrap();
    assert!(result.status.success() && !result.stdout.is_empty());
    result.stdout
}

fn samples(path: &str) -> i64 {
    let pcm = convert(path, &["-f", "s16le"]);
    let (frames, tail) = pcm.as_chunks::<2>();
    assert!(tail.is_empty());
    assert!(frames
        .iter()
        .any(|pair| i16::from_le_bytes(*pair).unsigned_abs() > 100));
    frames.len() as i64
}

impl Provider {
    pub fn new(token: String) -> Self {
        synthesize(QUESTION, "question.wav");
        synthesize(ANSWER, "answer.wav");
        // eSpeak NG writes mono 16-bit PCM. Count decoded frames at the native
        // rate to avoid rounding the charge during sample-rate conversion.
        let recording = fs::read("question.wav").unwrap();
        assert_eq!(&recording[..4], b"RIFF");
        assert_eq!(&recording[8..16], b"WAVEfmt ");
        let rate = i64::from(u32::from_le_bytes(recording[24..28].try_into().unwrap()));
        let frames = samples("question.wav");
        assert!(rate > 0 && frames > rate / 10);
        Self {
            wav: recording.into(),
            duration_ms: (frames * 1000 + rate - 1) / rate,
            mp3: convert(
                "answer.wav",
                &["-ar", "24000", "-codec:a", "libmp3lame", "-f", "mp3"],
            )
            .into(),
            calls: Default::default(),
            token,
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/v1/audio/transcriptions", post(transcribe))
            .route("/v1/chat/completions", post(chat))
            .route("/v1/audio/speech", post(speak))
            .with_state(self.clone())
    }

    fn record(&self, name: &'static str, headers: &HeaderMap) {
        self.calls.lock().unwrap().push(name);
        assert_eq!(headers.get_all(header::AUTHORIZATION).iter().count(), 1);
        assert!(headers[header::AUTHORIZATION] == format!("Bearer {}", self.token));
        for key in [
            "x-pod-user",
            "x-pod-session",
            "x-pod-profile",
            "x-api-key",
            "cookie",
        ] {
            assert!(!headers.contains_key(key));
        }
    }

    pub fn decode_retained(&self, clip: &Bytes) -> i64 {
        assert!(
            self.mp3 == *clip,
            "transcript must retain the synthesized bytes"
        );
        fs::write("received.mp3", clip).unwrap();
        let frames = samples("received.mp3");
        assert!(frames > 2400);
        frames
    }
}

async fn transcribe(State(f): State<Provider>, headers: HeaderMap, wav: Bytes) -> Json<Value> {
    f.record("stt", &headers);
    assert_eq!(headers[header::CONTENT_TYPE], "audio/wav");
    assert!(wav == f.wav, "recording changed in transit");
    Json(json!({"text":QUESTION,"usage":{"duration_ms":f.duration_ms}}))
}

async fn chat(State(f): State<Provider>, headers: HeaderMap, Json(input): Json<Value>) -> Response {
    f.record("llm", &headers);
    assert_eq!(input["model"], "model-eu");
    assert!(input.get("reasoning_effort").is_none());
    assert_eq!(input["stream"], true);
    assert_eq!(input["stream_options"]["include_usage"], true);
    let current = input["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(current["role"], "user");
    assert!(current["content"].to_string().contains(QUESTION));
    let mut stream = String::new();
    for chunk in [
        json!({"choices":[{"index":0,"delta":{"role":"assistant","content":ANSWER}}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14,
            "prompt_tokens_details":{"cached_tokens":2}}}),
    ] {
        stream.push_str(&format!("data: {chunk}\n\n"));
    }
    stream.push_str("data: [DONE]\n\n");
    ([(header::CONTENT_TYPE, "text/event-stream")], stream).into_response()
}

async fn speak(
    State(f): State<Provider>,
    headers: HeaderMap,
    Json(input): Json<Value>,
) -> Response {
    f.record("tts", &headers);
    assert_eq!(input["input"], ANSWER);
    assert_eq!(input["model"], "adapter-voice");
    assert_eq!(input["voice"], "pilot");
    assert_eq!(input["response_format"], "mp3");
    assert!(BILLED_CHARS > ANSWER.chars().count() as i64);
    let mut response = ([(header::CONTENT_TYPE, "audio/mpeg")], f.mp3).into_response();
    response.headers_mut().insert(
        "x-pod-billable-characters",
        BILLED_CHARS.to_string().parse().unwrap(),
    );
    response
}
