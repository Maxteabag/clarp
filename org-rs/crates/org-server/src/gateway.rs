//! Authenticated organization speech and chat. See docs/http-gateway.md for the
//! private adapter protocol and the boundaries of post-call settlement.
mod access;
mod config;
pub(crate) use config::credentials;
mod meter;
mod request;
mod response;
mod stream;

use access::Member;
use axum::extract::{Request, State};
use axum::response::Response;
use axum::routing::post;
use axum::{Extension, Router};
use config::Config;
use http::{header, HeaderValue, StatusCode};
use org_core::{extract_bearer_token, ApiError, AppState};
use request::Incoming;
use std::sync::Arc;

const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Service {
    Stt,
    Tts,
    Chat,
}

impl Service {
    fn path(self) -> &'static str {
        match self {
            Self::Stt => "/v1/audio/transcriptions",
            Self::Tts => "/v1/audio/speech",
            Self::Chat => "/v1/chat/completions",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Stt => "stt",
            Self::Tts => "tts",
            Self::Chat => "llm",
        }
    }
}

pub(crate) fn router() -> Router<AppState> {
    routes(
        std::env::var("POD_ORG_GATEWAY")
            .ok()
            .and_then(|raw| Config::parse(&raw)),
    )
}

fn routes(config: Option<Config>) -> Router<AppState> {
    let mut router = Router::new();
    for service in [Service::Stt, Service::Tts, Service::Chat] {
        router = router.route(service.path(), post(handle).layer(Extension(service)));
    }
    router
        .layer(Extension(config.map(Arc::new)))
        .layer(axum::middleware::map_response(
            |mut response: Response| async move {
                let headers = response.headers_mut();
                headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                headers.insert(
                    header::X_CONTENT_TYPE_OPTIONS,
                    HeaderValue::from_static("nosniff"),
                );
                response
            },
        ))
}

fn forbidden() -> ApiError {
    ApiError::forbidden("gateway_forbidden", "Organization gateway access denied")
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "gateway_unavailable",
        "Organization gateway unavailable",
    )
}

fn bad_upstream() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "provider_failure",
        "Provider response unavailable",
    )
}

async fn handle(
    State(state): State<AppState>,
    Extension(config): Extension<Option<Arc<Config>>>,
    Extension(service): Extension<Service>,
    request: Request,
) -> Result<Response, ApiError> {
    dispatch(state, config, service, request)
        .await
        .map_err(|error| {
            // SQLite errors can include private storage details.
            if error.status == StatusCode::INTERNAL_SERVER_ERROR {
                unavailable()
            } else {
                error
            }
        })
}

async fn dispatch(
    state: AppState,
    config: Option<Arc<Config>>,
    service: Service,
    request: Request,
) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    if parts.headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
        return Err(ApiError::unauthorized(
            "invalid_authorization",
            "One bearer token required",
        ));
    }
    if parts.uri.query().is_some() || parts.headers.contains_key(header::ORIGIN) {
        return Err(forbidden());
    }
    let member = Member::identify(state, extract_bearer_token(&parts)?, service).await?;
    let config = config
        .filter(|c| c.enabled(service))
        .ok_or_else(unavailable)?;
    let incoming = Incoming::read(service, &parts.headers, body).await?;
    let adapter = config
        .select(service, incoming.profile())
        .ok_or_else(forbidden)?;
    let call = member.bind(adapter.clone(), incoming.effort()).await?;
    let target = adapter
        .target(service, config.mock_loopback)
        .await
        .ok_or_else(unavailable)?;
    let streaming = incoming.streaming();
    let upstream = incoming.upstream(target, &call);
    call.check(true).await?;

    // Once dispatched, read the authoritative bill even when the caller
    // disconnects while the provider is still generating a response.
    tokio::spawn(async move {
        let result = upstream.send().await.map_err(|_| bad_upstream())?;
        response::forward(result, call, streaming).await
    })
    .await
    .map_err(|_| unavailable())?
}

#[cfg(test)]
pub(crate) fn test_routes(raw: &str) -> Router<AppState> {
    let config = Config::parse(raw).unwrap();
    assert!(config.mock_loopback);
    routes(Some(config))
}

#[cfg(test)]
mod tests;
