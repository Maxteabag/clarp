//! The organization owns both speech requests on a managed Host. Resolution
//! happens at use time because the verified bundle can change between turns.
//! Neither a refusal nor a broken configuration is permission to try BYOK.

use std::time::{Duration, Instant};

use axum::body::Bytes;
use clarp_org::EffectivePolicy;
use clarp_speech::listen::Heard;
use clarp_speech::speak::{Line, Mute, Speaker};
use http::StatusCode;
use serde_json::json;
use url::{Host, Url};

use super::Mouth;
use crate::config::{EffectiveGateway, GatewayConfig, HostMode};
use crate::fleet::AgentRecord;
use crate::org::OrgState;

pub(crate) use clarp_kernel::voice_profile::{
    ORGANIZATION as PROVIDER, ORGANIZATION_ENGINE as ENGINE, ORGANIZATION_VOICE as VOICE,
};

pub(crate) enum Route {
    Personal,
    LocalOnly,
    Unavailable,
    Managed(Endpoint),
}

impl Mouth {
    /// Build one non-secret policy snapshot for all agent rows. A local-only
    /// default does not prevent a different selected profile using speech.
    pub(crate) fn organization_profile(
        &self,
        directory: &crate::fleet::Directory,
    ) -> Option<clarp_kernel::voice_profile::Organization> {
        let bundle = self.org.bundle();
        let effective = self.org.gateway_for_bundle(&self.gateway, bundle.as_ref());
        let ready = match service(&self.org, &self.gateway, &effective, bundle.as_ref()) {
            Route::Personal => return None,
            Route::Managed(_) => true,
            Route::LocalOnly | Route::Unavailable => false,
        };
        let allowed = directory
            .members
            .iter()
            .chain(&directory.janitors)
            .map(|member| {
                let record = &member.record;
                (
                    record.agent_id.clone(),
                    ready && permitted(&effective, Some(record)),
                )
            })
            .collect();
        Some(clarp_kernel::voice_profile::Organization {
            default_allowed: ready && permitted(&effective, None),
            allowed,
            local_input: directory
                .setting(clarp_heard::ENGINE_KEY)
                .filter(|name| clarp_kernel::voice_profile::local_input(name))
                .map(str::to_owned),
        })
    }

    pub(crate) fn speech_route(&self, record: Option<&AgentRecord>) -> Route {
        resolve(&self.gateway, &self.org, record)
    }
}

fn resolve(config: &GatewayConfig, org: &OrgState, record: Option<&AgentRecord>) -> Route {
    let bundle = org.bundle();
    let effective = org.gateway_for_bundle(config, bundle.as_ref());
    match service(org, config, &effective, bundle.as_ref()) {
        Route::Managed(_) if !permitted(&effective, record) => Route::LocalOnly,
        route => route,
    }
}

fn service(
    org: &OrgState,
    config: &GatewayConfig,
    effective: &EffectiveGateway,
    bundle: Option<&clarp_org::PolicyBundle>,
) -> Route {
    if bundle.is_some_and(|b| !EffectivePolicy::from_bundle(b).cloud_speech_allowed()) {
        return Route::LocalOnly;
    }
    if effective.host_mode != HostMode::Managed {
        return Route::Personal;
    }
    if !effective.enabled || effective.api_key.trim().is_empty() {
        return Route::Unavailable;
    }
    let Some(pinned) = origin(&effective.base_url) else {
        return Route::Unavailable;
    };
    // A policy update may restrict speech but cannot repoint the operator's
    // per-user bearer to another server.
    if origin(&config.base_url).as_ref() != Some(&pinned) {
        return Route::Unavailable;
    }
    Route::Managed(Endpoint {
        agent: org.speech_http.clone(),
        origin: pinned,
        token: effective.api_key.clone(),
    })
}

fn permitted(effective: &EffectiveGateway, record: Option<&AgentRecord>) -> bool {
    if record.is_some_and(|r| !r.speaks_to_cloud()) {
        return false;
    }
    let profile = record
        .filter(|r| r.backend == clarp_backend::gateway::ID)
        .map(|r| r.model.trim())
        .filter(|id| !id.is_empty())
        .or_else(|| effective.default_profile_id());
    profile.is_none_or(|id| permits_profile(effective, id))
}

pub(crate) fn permits_profile(gateway: &EffectiveGateway, id: &str) -> bool {
    if gateway.profiles.is_empty() {
        return true;
    }
    let mut matches = gateway.profiles.iter().filter(|profile| profile.id == id);
    matches.next().is_some_and(|p| !p.local_only) && matches.next().is_none()
}

fn origin(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let loopback = match url.host()? {
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
        Host::Domain(name) => name == "localhost",
    };
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        return None;
    }
    let canonical = url.origin().ascii_serialization();
    (raw.strip_suffix('/').unwrap_or(raw) == canonical).then_some(canonical)
}

// No Debug or serialization: the only destination for the token is the
// Authorization header. Redirects, proxies and upstream error text stay out.
pub(crate) struct Endpoint {
    agent: std::sync::Arc<std::sync::OnceLock<ureq::Agent>>,
    origin: String,
    token: String,
}

fn client() -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(60)))
        .build()
        .into()
}

fn accepted(response: http::Response<ureq::Body>) -> Result<ureq::Body, StatusCode> {
    match response.status() {
        StatusCode::OK => Ok(response.into_body()),
        status @ (StatusCode::PAYMENT_REQUIRED
        | StatusCode::FORBIDDEN
        | StatusCode::TOO_MANY_REQUESTS) => Err(status),
        _ => Err(StatusCode::BAD_GATEWAY),
    }
}

impl Endpoint {
    pub(crate) async fn transcribe(
        self,
        audio: Bytes,
        content_type: String,
    ) -> Result<Heard, StatusCode> {
        if !content_type.starts_with("audio/") {
            return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        tokio::task::spawn_blocking(move || {
            #[derive(serde::Deserialize)]
            struct Transcript {
                text: String,
            }
            let start = Instant::now();
            let response = self
                .agent
                .get_or_init(client)
                .post(format!("{}/v1/audio/transcriptions", self.origin))
                .header("Authorization", format!("Bearer {}", self.token))
                .header("Content-Type", content_type)
                .send(audio.as_ref())
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            let bytes = accepted(response)?
                .with_config()
                .limit(1024 * 1024)
                .read_to_vec()
                .map_err(|_| StatusCode::BAD_GATEWAY)?;
            let transcript: Transcript =
                serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_GATEWAY)?;
            Ok(Heard::text(transcript.text, start.elapsed().as_secs_f64()))
        })
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    }

    fn synthesize(&self, input: &str) -> Result<Vec<u8>, StatusCode> {
        let response = self
            .agent
            .get_or_init(client)
            .post(format!("{}/v1/audio/speech", self.origin))
            .header("Authorization", format!("Bearer {}", self.token))
            .send_json(json!({
                "input": clarp_speech::markup::strip_ssml_for_plain_tts(input),
                "voice": VOICE, "model": "pilot-voice", "response_format": "mp3"
            }))
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let mut body = accepted(response)?;
        if !body
            .mime_type()
            .is_some_and(|mime| mime.eq_ignore_ascii_case("audio/mpeg"))
        {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let bytes = body
            .with_config()
            .limit(32 * 1024 * 1024)
            .read_to_vec()
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if !bytes.starts_with(b"ID3") && !matches!(&bytes[..], [0xff, b, ..] if b & 0xe0 == 0xe0) {
            return Err(StatusCode::BAD_GATEWAY);
        }
        Ok(bytes)
    }
}

impl Speaker for Endpoint {
    fn speak(&self, line: Line<'_>, sink: &mut dyn FnMut(&[u8])) -> Result<u64, Mute> {
        let bytes = self.synthesize(line.text).map_err(|status| Mute::Failed {
            why: format!("organization speech failed ({})", status.as_u16()),
            begun: false,
        })?;
        sink(&bytes);
        Ok(bytes.len() as u64)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn gateway() -> GatewayConfig {
        let mut config = GatewayConfig::default();
        config.managed_mode = true;
        config.base_url = "https://org.example".into();
        config.set_api_key("synthetic");
        config
    }

    fn bundle() -> crate::org::PolicyBundle {
        serde_json::from_value(json!({
            "org_id": "org", "revision": 1, "issued_at": 1, "user_id": "user",
            "effective_classification": "internal", "signature": "",
            "routing": { "managed_mode":true, "gateway_url":"https://org.example" }
        }))
        .unwrap()
    }

    #[test]
    fn no_personal_speech_while_waiting_for_enrollment_or_after_revocation() {
        let org = OrgState::new();
        org.require_bundle();
        let mut config = gateway();
        config.managed_mode = false;
        assert!(matches!(resolve(&config, &org, None), Route::Unavailable));
        org.set_verified(bundle());
        assert!(matches!(resolve(&config, &org, None), Route::Managed(_)));
        org.clear();
        assert!(matches!(resolve(&config, &org, None), Route::Unavailable));
    }

    #[test]
    fn only_the_configured_origin_can_receive_the_bearer() {
        for bad in [
            "https://user@org.example",
            "http://org.example",
            "https://org.example/path",
            "https://org.example/..",
            "https://org.example?redirect=1",
            "https://org.example/#tag",
            "http://127.0.0.1:80@other.example",
            "https://org.example\\@other.example",
        ] {
            assert!(origin(bad).is_none());
        }
        assert!(origin("http://127.0.0.1:3000").is_some());
        assert!(origin("http://[::1]:3000/").is_some());
        let org = OrgState::new();
        let config = gateway();
        let mut policy = bundle();
        policy.routing.as_mut().unwrap().gateway_url = "https://other.example".into();
        org.set_verified(policy);
        assert!(matches!(resolve(&config, &org, None), Route::Unavailable));
    }

    #[test]
    fn policy_changes_and_missing_credentials_never_select_personal_engines() {
        let org = OrgState::new();
        let mut config = gateway();
        config.enabled = true;
        config.managed_mode = false;
        assert!(matches!(resolve(&config, &org, None), Route::Personal));
        let mut policy = bundle();
        org.set_verified(policy.clone());
        assert!(matches!(resolve(&config, &org, None), Route::Managed(_)));
        policy.require_local_stt = true;
        org.set_verified(policy.clone());
        assert!(matches!(resolve(&config, &org, None), Route::LocalOnly));
        policy.require_local_stt = false;
        policy.effective_classification = "confidential_local".into();
        org.set_verified(policy);
        assert!(matches!(resolve(&config, &org, None), Route::LocalOnly));
        org.set_verified(bundle());
        let mut record = AgentRecord::default();
        record.cloud_speech = Some(false);
        assert!(matches!(
            resolve(&config, &org, Some(&record)),
            Route::LocalOnly
        ));
        config.set_api_key("");
        assert!(matches!(resolve(&config, &org, None), Route::Unavailable));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_warm_transport_rechecks_the_route_and_uses_the_current_bearer() {
        use axum::extract::ConnectInfo;
        use axum::http::HeaderMap;
        use axum::routing::post;
        use std::net::SocketAddr;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = gateway();
        config.enabled = true;
        config.base_url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let app =
            axum::Router::new().route(
                "/v1/audio/transcriptions",
                post(
                    move |ConnectInfo(peer): ConnectInfo<SocketAddr>,
                          headers: HeaderMap,
                          _: Bytes| async move {
                        tx.send((peer, headers["authorization"].clone())).unwrap();
                        axum::Json(json!({"text":"hello"}))
                    },
                ),
            );
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let org = OrgState::new();
        let mut first = None;
        for bearer in ["original", "rotated"] {
            config.set_api_key(bearer);
            let Route::Managed(endpoint) = resolve(&config, &org, None) else {
                panic!("missing managed endpoint");
            };
            endpoint
                .transcribe(Bytes::from_static(b"RIFF"), "audio/wav".into())
                .await
                .unwrap();
            let (peer, auth) = rx.recv().await.unwrap();
            assert_eq!(auth, format!("Bearer {bearer}"));
            assert_eq!(peer, *first.get_or_insert(peer));
        }
        org.require_bundle();
        assert!(matches!(resolve(&config, &org, None), Route::Unavailable));
        assert!(rx.try_recv().is_err());
        assert!(OrgState::new().speech_http.get().is_none());
        task.abort();
    }
}
