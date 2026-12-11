//! One browser sign-in owns one loopback listener. Dropping the future on timeout
//! closes the socket, including while a browser is still sending headers.
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use url::form_urlencoded;

pub struct BrowserCallback(TcpListener);

impl BrowserCallback {
    pub async fn bind() -> Result<Self, String> {
        TcpListener::bind("127.0.0.1:0")
            .await
            .map(Self)
            .map_err(|e| format!("Could not start the local sign-in listener: {e}"))
    }

    pub fn redirect_uri(&self) -> Result<String, String> {
        self.0
            .local_addr()
            .map(|addr| format!("http://{addr}/callback"))
            .map_err(|e| format!("Could not determine the sign-in address: {e}"))
    }

    pub async fn receive(self, expected: &str) -> Result<String, String> {
        if expected.is_empty() {
            return Err("The organization returned an incomplete sign-in response.".into());
        }
        loop {
            let (mut stream, _) = self.0.accept().await.map_err(|e| e.to_string())?;
            // A speculative browser connection, an unrelated tab, or a favicon
            // request must not end the sign-in.
            if let Ok(Some(result)) =
                timeout(Duration::from_secs(5), handle(&mut stream, expected)).await
            {
                return result;
            }
        }
    }
}

fn parse(line: &str, expected: &str) -> Option<Result<String, String>> {
    let mut parts = line.split_ascii_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    let query = parts.next()?.strip_prefix("/callback?")?;
    if query.contains('#') || !matches!(parts.next()?, "HTTP/1.1" | "HTTP/1.0") || parts.next().is_some() {
        return None;
    }
    let (mut code, mut state, mut error) = (None, None, None);
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        let dest = match key.as_ref() {
            "code" => &mut code,
            "state" => &mut state,
            "error" => &mut error,
            _ => continue,
        };
        if dest.replace(value).is_some() {
            return None;
        }
    }
    if state.as_deref()? != expected {
        return None;
    }
    match (code, error) {
        (Some(value), None) if !value.trim().is_empty() => Some(Ok(value.into_owned())),
        (None, Some(_)) => Some(Err("Sign-in was declined. Try again or use an invite.".into())),
        _ => None,
    }
}

async fn handle(stream: &mut TcpStream, expected: &str) -> Option<Result<String, String>> {
    let mut buf = [0; 16384];
    let mut used = 0;
    loop {
        let n = stream.read(&mut buf[used..]).await.ok()?;
        if n == 0 {
            return None;
        }
        used += n;
        if buf[..used].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let line = buf[..used].split(|b| *b == b'\n').next()?;
    let result = parse(std::str::from_utf8(line).ok()?, expected);
    let (status, body) = match &result {
        Some(Ok(_)) => ("200 OK", "Return to Pod to finish signing in. You can close this tab."),
        Some(Err(_)) => ("200 OK", "Sign-in cancelled. Return to Pod to try again."),
        None => ("400 Bad Request", "This page does not match the current sign-in."),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    // Closing the tab early does not invalidate an already received code.
    let _ = stream.write_all(response.as_bytes()).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ambiguous_or_unrelated_returns() {
        for target in [
            "/other?code=x&state=s",
            "/callback?code=x",
            "/callback?state=s&state=s&code=x",
            "/callback?state=s&code=x&code=y",
            "/callback?state=s&code=x&error=no",
            "/callback?state=other&code=x",
        ] {
            assert!(parse(&format!("GET {target} HTTP/1.1"), "s").is_none());
        }
        assert!(matches!(parse("GET /callback?state=s&error=no HTTP/1.1", "s"), Some(Err(_))));
    }

    #[tokio::test]
    async fn timeout_releases_socket() {
        let callback = BrowserCallback::bind().await.unwrap();
        let addr = callback.0.local_addr().unwrap();
        assert!(timeout(Duration::from_millis(50), callback.receive("s")).await.is_err());
        assert!(TcpStream::connect(addr).await.is_err());
    }

    #[tokio::test]
    async fn ignores_unrelated_then_reads_fragmented_redirect() {
        let callback = BrowserCallback::bind().await.unwrap();
        let addr = callback.0.local_addr().unwrap();
        let browser = async {
            for target in ["/favicon.ico", "/callback?code=A%2BB&state=s"] {
                let mut stream = TcpStream::connect(addr).await.unwrap();
                stream.write_all(b"GET ").await.unwrap();
                tokio::task::yield_now().await;
                stream.write_all(format!("{target} HTTP/1.1\r\n\r\n").as_bytes()).await.unwrap();
                let mut reply = String::new();
                stream.read_to_string(&mut reply).await.unwrap();
                assert!(reply.contains("Cache-Control: no-store"));
                assert!(!reply.contains("Signed in"));
            }
        };
        let (result, ()) = tokio::join!(timeout(Duration::from_secs(3), callback.receive("s")), browser);
        assert_eq!(result.unwrap().unwrap(), "A+B");
    }
}
