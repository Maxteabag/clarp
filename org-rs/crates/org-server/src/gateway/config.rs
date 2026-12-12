//! Only the operator can select origins, credentials, model bindings and rates.
use super::{meter::Rate, Service};
use http::HeaderValue;
use org_core::{resolve_and_pin_outbound_url, validate_outbound_url, PinnedOutboundTarget};
use serde::Deserialize;
use std::collections::HashSet;
use std::io::Read;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Config {
    #[serde(default)]
    pub mock_loopback: bool,
    stt: Option<Adapter>,
    tts: Option<Adapter>,
    #[serde(default)]
    llm: Vec<Adapter>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Adapter {
    base_url: String,
    private_ip: Option<IpAddr>,
    // Only the immutable operator pin may outlive a request. Credentials and
    // admission are checked separately for every call.
    #[serde(skip)]
    pinned_client: Arc<OnceCell<reqwest::Client>>,
    token_file: PathBuf,
    #[serde(default)]
    pub profile: String,
    #[serde(default)]
    pub local_only: bool,
    #[serde(default)]
    pub model: String,
    pub usd: Rate,
    pub nok: Rate,
}

impl Config {
    pub fn parse(raw: &str) -> Option<Self> {
        let config: Self = serde_json::from_str(raw).ok()?;
        let mut ids = HashSet::new();
        let mock = config.mock_loopback;
        for adapter in &config.llm {
            if !adapter.valid(Service::Chat, mock) || !ids.insert(&adapter.profile) {
                return None;
            }
        }
        if config
            .stt
            .as_ref()
            .is_some_and(|a| !a.valid(Service::Stt, mock))
            || config
                .tts
                .as_ref()
                .is_some_and(|a| !a.valid(Service::Tts, mock))
        {
            return None;
        }
        Some(config)
    }

    pub fn enabled(&self, service: Service) -> bool {
        match service {
            Service::Stt => self.stt.is_some(),
            Service::Tts => self.tts.is_some(),
            Service::Chat => !self.llm.is_empty(),
        }
    }

    pub fn select(&self, service: Service, profile: &str) -> Option<&Adapter> {
        match service {
            Service::Stt => self.stt.as_ref(),
            Service::Tts => self.tts.as_ref(),
            Service::Chat => self.llm.iter().find(|a| a.profile == profile),
        }
    }
}

impl Adapter {
    fn valid(&self, service: Service, mock: bool) -> bool {
        let named = |s: &str| !s.is_empty() && s.trim() == s && !s.chars().any(char::is_control);
        let fields = match service {
            Service::Stt => self.model.is_empty() && self.profile.is_empty() && !self.local_only,
            Service::Tts => named(&self.model) && self.profile.is_empty() && !self.local_only,
            Service::Chat => named(&self.model) && named(&self.profile),
        };
        fields
            && self.token_file.is_absolute()
            && self.usd.valid(service)
            && self.nok.valid(service)
            && self.valid_origin(mock)
    }

    fn valid_origin(&self, mock: bool) -> bool {
        let Some((_, authority)) = self.base_url.split_once("://") else {
            return false;
        };
        // Reject paths before URL parsing can normalize traversal into "/".
        if authority
            .strip_suffix('/')
            .unwrap_or(authority)
            .contains(['/', '\\', '@', '?', '#'])
            || self.base_url.chars().any(char::is_whitespace)
        {
            return false;
        }
        let Ok(url) = validate_outbound_url(&self.base_url, mock) else {
            return false;
        };
        let Some(host) = url.host_str() else {
            return false;
        };
        if url.port() == Some(0) {
            return false;
        }
        let literal = host.trim_matches(['[', ']']).parse::<IpAddr>().ok();
        if mock {
            return url.scheme() == "http"
                && self.private_ip.is_none()
                && literal.is_some_and(|ip| ip.is_loopback());
        }
        if let Some(pin) = self.private_ip {
            return crate::operator_target::valid(&url, pin);
        }
        !self.local_only
    }

    pub async fn target(&self, service: Service, mock: bool) -> Option<PinnedOutboundTarget> {
        let mut url = validate_outbound_url(&self.base_url, mock).ok()?;
        url.set_path(service.path());
        let Some(pin) = self.private_ip else {
            return tokio::time::timeout(
                Duration::from_secs(10),
                resolve_and_pin_outbound_url(url.as_str(), mock),
            )
            .await
            .ok()?
            .ok();
        };
        let client = self
            .pinned_client
            .get_or_try_init(|| async {
                crate::operator_target::pinned(url.as_str(), pin)
                    .map(|target| target.client)
                    .ok_or(())
            })
            .await
            .ok()?;
        Some(PinnedOutboundTarget {
            url,
            client: client.clone(),
        })
    }

    // Rotate by replacing a private regular file. Never include its path or
    // contents in an error. Read on the blocking pool, outside any DB lock.
    pub fn credential(&self) -> Option<Credential> {
        if !self.token_file.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let file = std::fs::File::open(&self.token_file).ok()?;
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
        Some(Credential(auth))
    }
}

pub(super) struct Credential(pub HeaderValue);

impl Credential {
    pub fn secret(&self) -> &str {
        self.0
            .to_str()
            .expect("ASCII token")
            .trim_start_matches("Bearer ")
    }
}

pub(crate) fn credentials() -> Option<Vec<String>> {
    if std::env::var_os("POD_ORG_GATEWAY").is_none() {
        return Some(Vec::new());
    }
    let cfg = Config::parse(&std::env::var("POD_ORG_GATEWAY").ok()?)?;
    cfg.llm
        .iter()
        .chain(cfg.stt.iter())
        .chain(cfg.tts.iter())
        .map(|a| Some(a.credential()?.secret().to_owned()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn transport_belongs_to_one_pinned_adapter() {
        let raw = r#"{"stt":{"base_url":"https://voice.example.invalid",
            "private_ip":"10.2.3.4","token_file":"/private/key","usd":100,"nok":1100}}"#;
        let adapter = || Config::parse(raw).unwrap().stt.unwrap();
        let first = adapter();
        let copy = first.clone();
        let other = adapter();
        assert!(!first.pinned_client.initialized());
        let (a, b) = tokio::join!(
            first.target(Service::Stt, false),
            copy.target(Service::Stt, false)
        );
        assert_eq!(a.unwrap().url.path(), Service::Stt.path());
        assert_eq!(b.unwrap().url.path(), Service::Stt.path());
        assert!(std::ptr::eq(
            first.pinned_client.get().unwrap(),
            copy.pinned_client.get().unwrap()
        ));
        assert!(!other.pinned_client.initialized());
        let mock = r#"{"mock_loopback":true,"stt":{"base_url":"http://127.0.0.1",
            "token_file":"/private/key","usd":100,"nok":1100}}"#;
        let local = Config::parse(mock).unwrap().stt.unwrap();
        assert!(local.target(Service::Stt, true).await.is_some());
        assert!(!local.pinned_client.initialized());
    }
}
