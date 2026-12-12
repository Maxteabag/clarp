//! One short-lived IPv4 listener per browser sign-in. Compare the raw
//! request target before decoding the query so dot segments and escaped
//! paths cannot alias the registered callback.
use super::{Failure, Result};
use clarp_core::tr;
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const PATH: &str = "/connector-callback";

pub(super) struct Listener {
    socket: TcpListener,
    authority: String,
}

impl Listener {
    pub async fn bind() -> Result<Self> {
        let socket = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|_| Failure::Browser)?;
        let authority = socket
            .local_addr()
            .map_err(|_| Failure::Browser)?
            .to_string();
        Ok(Self { socket, authority })
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://{}{PATH}", self.authority)
    }

    pub async fn receive(self, state: &str) -> Result<Value> {
        timeout(Duration::from_secs(300), async {
            // Browsers may preconnect an idle socket before the real GET.
            let mut requests = FuturesUnordered::new();
            loop {
                tokio::select! {
                    accepted = self.socket.accept(), if requests.len() < 16 => {
                        let (stream, _) = accepted.map_err(|_| Failure::Browser)?;
                        requests.push(timeout(Duration::from_secs(5), read(stream, &self.authority, state)));
                    }
                    Some(reply) = requests.next(), if !requests.is_empty() => {
                        if let Ok(Some(grant)) = reply {
                            return grant;
                        }
                    }
                }
            }
        }).await.map_err(|_| Failure::Timeout)?
    }
}

async fn read(mut stream: TcpStream, authority: &str, state: &str) -> Option<Result<Value>> {
    let mut bytes = [0; 16384];
    let mut used = 0;
    let result = loop {
        let n = stream.read(&mut bytes[used..]).await.ok()?;
        if n == 0 {
            break None;
        }
        used += n;
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(&bytes[..used]) {
            Ok(httparse::Status::Partial) => continue,
            Ok(httparse::Status::Complete(_)) => break parse(&request, authority, state),
            Err(_) => break None,
        }
    };
    let (status, message) = if result.is_some() {
        (
            "200 OK",
            // i18n: Browser page after a connector callback. The app shows the final sign-in result.
            tr!("Return to the desktop app to check the connection."),
        )
    } else {
        // i18n: Browser page for an invalid or unrelated connector callback.
        ("400 Bad Request", tr!("Invalid sign-in response."))
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Type: text/plain; charset=utf-8\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{message}",
        message.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    result
}

fn parse(
    request: &httparse::Request<'_, '_>,
    authority: &str,
    state: &str,
) -> Option<Result<Value>> {
    let mut hosts = request
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("host"));
    if request.method != Some("GET")
        || hosts.next()?.value != authority.as_bytes()
        || hosts.next().is_some()
    {
        return None;
    }
    let (path, query) = request.path?.split_once('?')?;
    if path != PATH || query.contains('#') {
        return None;
    }
    let mut body = json!({});
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if matches!(key.as_ref(), "state" | "code" | "iss" | "error") {
            if body.get(key.as_ref()).is_some() || value.trim().is_empty() {
                return None;
            }
            body[key.as_ref()] = Value::String(value.into_owned());
        }
    }
    if body["state"].as_str()? != state {
        return None;
    }
    if body.get("error").is_some() {
        return Some(Err(Failure::Denied));
    }
    body.get("code")?;
    Some(Ok(body))
}
