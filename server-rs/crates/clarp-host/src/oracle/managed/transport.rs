//! Exactly one upgrade to the pinned authority. The single-stream handshake
//! never follows a redirect and cannot retry after a possible quota hold.
use super::{Account, App, Lease};
use crate::calls::Voice;
use futures_util::{SinkExt, StreamExt};
use http::{HeaderValue, header::AUTHORIZATION};
use serde_json::Value;
use std::time::Duration;
use tokio::net::{TcpStream, lookup_host};
use tokio::time::timeout;
use tokio_tungstenite::client_async_tls_with_config;
use tokio_tungstenite::tungstenite::{
    Error, Message, client::IntoClientRequest, protocol::WebSocketConfig,
};
use url::Url;

const LIMIT: usize = 1024 * 1024;

impl Lease {
    pub(in crate::oracle) async fn connect(&self, app: &App) -> Option<Voice> {
        timeout(Duration::from_secs(10), self.upgrade(app))
            .await
            .ok()?
    }

    pub(in crate::oracle) async fn setup(
        &self,
        app: &App,
        socket: &mut Voice,
        frame: Value,
    ) -> Option<Value> {
        let setup = async {
            if !self.current(app) {
                return None;
            }
            socket.send(Message::text(frame.to_string())).await.ok()?;
            loop {
                let ack: Value = match socket.next().await?.ok()? {
                    Message::Text(text) => serde_json::from_str(&text).ok()?,
                    Message::Binary(bytes) => serde_json::from_slice(&bytes).ok()?,
                    Message::Ping(_) | Message::Pong(_) => continue,
                    _ => return None,
                };
                return (ack["setupComplete"].is_object()
                    && ack
                        .as_object()?
                        .keys()
                        .all(|key| matches!(key.as_str(), "setupComplete" | "podOracleReady"))
                    && ack["podOracleReady"] == 1
                    && self.current(app))
                .then_some(ack);
            }
        };
        let revoked = async {
            while self.current(app) {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        tokio::select! {
            _ = revoked => None,
            answer = timeout(Duration::from_secs(10), setup) => answer.ok()?,
        }
    }

    async fn upgrade(&self, app: &App) -> Option<Voice> {
        let mut url = Url::parse(&self.origin).ok()?;
        let test = url.scheme() == "http";
        url.set_scheme(if test { "ws" } else { "wss" }).ok()?;
        url.set_path("/v1/live/gemini/ws");
        let host = url.host_str()?.trim_matches(['[', ']']);
        let addresses: Vec<_> = lookup_host((host, url.port_or_known_default()?))
            .await
            .ok()?
            .collect();
        if addresses.iter().any(|addr| {
            let ip = addr.ip().to_canonical();
            ip.is_unspecified() || ip.is_multicast() || ip.is_loopback() != test
        }) {
            return None;
        }
        let stream = TcpStream::connect(addresses.as_slice()).await.ok()?;
        stream.set_nodelay(true).ok()?;
        if !self.current(app) {
            return None;
        }
        let mut request = url.as_str().into_client_request().ok()?;
        let mut header = match &self.account {
            Account::Org => {
                HeaderValue::from_str(&format!("Bearer {}", app.config.gateway.api_key())).ok()?
            }
            Account::Computer(link) => link.authorization(&app.mouth.central)?,
        };
        header.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, header);
        let config = WebSocketConfig::default()
            .max_frame_size(Some(LIMIT))
            .max_message_size(Some(LIMIT));
        let trust = crate::connector::trust_of_the_web()?;
        match client_async_tls_with_config(request, stream, Some(config), Some(trust)).await {
            Ok((socket, _)) => Some(socket),
            Err(Error::Http(response)) if response.status() == 401 => {
                if let Account::Computer(link) = &self.account
                    && link.rejected(app.mouth.central.clone()).await
                {
                    app.hub
                        .publish(crate::profile::changed_for_all(), app.clock.now_ms());
                }
                None
            }
            _ => None,
        }
    }
}
