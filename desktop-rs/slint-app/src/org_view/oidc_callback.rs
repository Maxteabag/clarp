//! Browser handoff for desktop SSO. The surrounding timeout owns the
//! listener, so cancelling sign-in cannot leave a blocking accept running.
use std::net::TcpListener;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

fn parse(line: &str, expected: &str) -> Result<(String, String), String> {
    let mut parts = line.split_ascii_whitespace();
    let target = parts
        .next()
        .filter(|&method| method == "GET")
        .and_then(|_| parts.next())
        .filter(|path| path.starts_with("/callback?"))
        .ok_or("Unexpected sign-in callback path.")?;
    let parsed = url::Url::parse(&format!("http://127.0.0.1{target}"))
        .map_err(|_| "Malformed sign-in callback URL.")?;
    let mut code = None;
    let mut state = None;
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "code" if code.is_none() => code = Some(value.into_owned()),
            "state" if state.is_none() => state = Some(value.into_owned()),
            "code" | "state" => return Err("Duplicate sign-in parameter.".into()),
            "error" => return Err(format!("Identity provider returned error: {value}")),
            _ => {}
        }
    }
    if expected.is_empty() || state.as_deref() != Some(expected) {
        return Err("SSO state mismatch; sign-in aborted.".into());
    }
    let code = code
        .filter(|s| !s.is_empty())
        .ok_or("Missing sign-in code.")?;
    Ok((code, expected.to_owned()))
}

pub(super) async fn receive(
    listener: TcpListener,
    expected: &str,
) -> Result<(String, String), String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?;
    let (mut stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
    let mut line = String::new();
    // A browser request can span packets, particularly with long Entra codes.
    BufReader::new((&mut stream).take(65536))
        .read_line(&mut line)
        .await
        .map_err(|e| e.to_string())?;
    let result = if line.ends_with('\n') {
        parse(&line, expected)
    } else {
        Err("Incomplete sign-in request.".into())
    };
    let (status, body) = if result.is_ok() {
        (
            "200 OK",
            "Return to Pod Desktop to finish signing in. You can close this tab.",
        )
    } else {
        (
            "400 Bad Request",
            "Sign-in was not completed. Return to Pod Desktop.",
        )
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_is_bound_to_the_pending_sign_in() {
        for line in [
            "GET /callback?code=x&state=other HTTP/1.1",
            "GET /callback?code=x&state=s&state=s HTTP/1.1",
            "GET /other?code=x&state=s HTTP/1.1",
            "GET /callback?error=denied&state=s HTTP/1.1",
            "GET /callback?state=s HTTP/1.1",
        ] {
            assert!(parse(line, "s").is_err());
        }
    }

    #[tokio::test]
    async fn browser_redirect_can_span_multiple_packets() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let receive = tokio::spawn(receive(listener, "s"));
        let mut browser = tokio::net::TcpStream::connect(addr).await.unwrap();
        let code = "a".repeat(5000);
        browser
            .write_all(format!("GET /callback?code={code}").as_bytes())
            .await
            .unwrap();
        browser
            .write_all(b"%2B%26&state=s HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        browser.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"));
        assert!(!reply.contains(&code));
        assert_eq!(
            receive.await.unwrap().unwrap(),
            (format!("{code}+&"), "s".into())
        );
    }
}
