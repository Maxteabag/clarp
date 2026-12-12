use super::meter::Prices;
use http::HeaderValue;
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

const ENDPOINT: &str = "wss://europe-west4-aiplatform.googleapis.com/ws/google.cloud.aiplatform.v1.LlmBidiService/BidiGenerateContent";
const MODEL: &str = "gemini-live-2.5-flash-native-audio";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    project: String,
    token_file: PathBuf,
    max_seconds: u32,
    pub prices: Prices,
    #[cfg(test)]
    #[serde(skip)]
    pub mock: Option<std::net::SocketAddr>,
}

impl Config {
    pub fn from_env() -> Option<Self> {
        Self::parse(&std::env::var("POD_ORG_LIVE_GEMINI").ok()?)
    }

    pub fn parse(raw: &str) -> Option<Self> {
        let config: Self = serde_json::from_str(raw).ok()?;
        let id = config.project.as_bytes();
        ((6..=30).contains(&id.len())
            && id[0].is_ascii_lowercase()
            && !id.ends_with(b"-")
            && id
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
            && config.token_file.is_absolute()
            && config.max_seconds > 0
            && config.prices.valid())
        .then_some(config)
    }

    pub fn duration(&self) -> Duration {
        Duration::from_secs(self.max_seconds.into())
    }

    pub fn endpoint(&self) -> String {
        #[cfg(test)]
        if let Some(addr) = self.mock {
            assert!(addr.ip().is_loopback());
            return format!(
                "ws://{addr}/ws/google.cloud.aiplatform.v1.LlmBidiService/BidiGenerateContent"
            );
        }
        ENDPOINT.to_owned()
    }

    pub fn setup(&self) -> Value {
        let model = format!(
            "projects/{}/locations/europe-west4/publishers/google/models/{MODEL}",
            self.project
        );
        json!({"setup": {
            "model": model,
            "generationConfig": {"responseModalities":["AUDIO"]},
            "contextWindowCompression":{"triggerTokens":"16384","slidingWindow":{"targetTokens":"8192"}}
        }})
    }

    pub fn authorization(&self) -> Option<HeaderValue> {
        // Reject predictable non-regular paths (especially FIFOs) before open.
        if !self.token_file.is_file() {
            return None;
        }
        let file = File::open(&self.token_file).ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return None;
            }
        }
        let mut data = String::new();
        file.take(8193).read_to_string(&mut data).ok()?;
        let token = data.trim_end_matches(['\r', '\n']);
        if data.len() > 8192
            || token.is_empty()
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~+/=".contains(&b))
        {
            return None;
        }
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
        auth.set_sensitive(true);
        Some(auth)
    }
}

pub(crate) fn credentials() -> Option<Vec<String>> {
    if std::env::var_os("POD_ORG_LIVE_GEMINI").is_none() {
        return Some(Vec::new());
    }
    let auth = Config::from_env()?.authorization()?;
    Some(vec![auth
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?
        .to_owned()])
}
