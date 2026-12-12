use super::*;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    time::timeout,
};

async fn callback(authority: &str, host: &str, target: &str) -> bool {
    let mut stream = TcpStream::connect(authority).await.unwrap();
    let request = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.contains("Cache-Control: no-store"));
    assert!(!response.contains("test-code"));
    response.starts_with("HTTP/1.1 200 ")
}

#[tokio::test]
async fn connectors_ignore_wrong_authority_path_state_and_duplicate_parameters() {
    let listener = callback::Listener::bind().await.unwrap();
    let uri = listener.redirect_uri();
    let host = uri
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let _idle = TcpStream::connect(host).await.unwrap();
    let receiver = tokio::spawn(listener.receive("expected"));
    let valid = "/connector-callback?state=expected&code=test-code";
    assert!(!callback(host, "localhost", valid).await);
    for target in [
        "/different?state=expected&code=test-code",
        "/x/../connector-callback?state=expected&code=test-code",
        "/connector-callback/?state=expected&code=test-code",
        "/connector-callback?state=other&code=test-code",
        "/connector-callback?state=expected&state=other&code=test-code",
        "/connector-callback?state=expected&code=test-code&code=again",
        "/connector-callback?state=expected&code=test-code&iss=a&iss=b",
        "/connector-callback?state=expected&code=",
        "/connector-callback?code=test-code",
        "/connector-callback?state=wrong&error=denied",
    ] {
        assert!(!callback(host, host, target).await);
    }
    assert!(callback(host, host, valid).await);
    let body = receiver.await.unwrap().unwrap();
    assert!(body == json!({"state":"expected","code":"test-code"}));
    assert!(TcpStream::connect(host).await.is_err());
}

#[tokio::test]
async fn connectors_declined_sign_in_does_not_produce_a_grant() {
    let listener = callback::Listener::bind().await.unwrap();
    let uri = listener.redirect_uri();
    let host = uri
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    let receiver = tokio::spawn(listener.receive("expected"));
    assert!(
        callback(
            host,
            host,
            "/connector-callback?state=expected&error=denied&code=test-code"
        )
        .await
    );
    assert!(matches!(receiver.await.unwrap(), Err(Failure::Denied)));
}

#[tokio::test(start_paused = true)]
async fn connectors_expire_when_browser_does_not_return() {
    let listener = callback::Listener::bind().await.unwrap();
    assert!(matches!(
        listener.receive("state").await,
        Err(Failure::Timeout)
    ));
}

#[tokio::test]
async fn connectors_cannot_reuse_another_device_session() {
    let api = ApiClient::new(tokio::runtime::Handle::current(), |_| {});
    let url = Url::parse("https://host.test/").unwrap();
    api.set_endpoint(url.clone(), "first");
    let old = api.connectors().unwrap();
    api.set_endpoint(url, "second");
    assert!(!old.current());
    assert!(!old.same_session(&api.connectors().unwrap()));
    assert!(old.disconnect("a").await.is_err());
    assert!(
        OrgHttpClient::new("https://org.test", "")
            .connectors()
            .is_none()
    );
}

// Real loopback HTTP on both sides of the desktop. The browser launcher is
// injected and the server captures only the redirect address for the test.
async fn round_trip(org: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/prefix", listener.local_addr().unwrap());
    let client = if org {
        OrgHttpClient::new(base, "fixture").connectors().unwrap()
    } else {
        let api = ApiClient::new(tokio::runtime::Handle::current(), |_| {});
        api.set_endpoint(Url::parse(&base).unwrap(), "fixture");
        api.connectors().unwrap()
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut tx = Some(tx);
        let route = if org {
            "/prefix/v1/connectors"
        } else {
            "/prefix/connectors"
        };
        for action in ["", "connect", "callback", "policy", "disconnect"] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let target = if action.is_empty() {
                format!("GET {route}")
            } else {
                format!("POST {route}/a%2Fb/{action}")
            };
            assert_eq!(line, format!("{target} HTTP/1.1\r\n"));
            let mut size = 0;
            let mut authorized = false;
            let mut desktop = false;
            loop {
                line.clear();
                assert!(stream.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                let (k, v) = line.trim().split_once(':').unwrap();
                match k.to_lowercase().as_str() {
                    "authorization" => authorized = v.trim() == "Bearer fixture",
                    "x-clarp-client" => desktop = v.trim().starts_with("desktop/"),
                    "content-length" => size = v.trim().parse().unwrap(),
                    _ => {}
                }
            }
            assert!(authorized && (org || desktop));
            let mut buf = vec![0; size];
            stream.read_exact(&mut buf).await.unwrap();
            let body: Value = if size == 0 {
                Value::Null
            } else {
                serde_json::from_slice(&buf).unwrap()
            };
            let reply = match action {
                "" => json!({"connectors":[{"id":"a/b","name":"Generic","url":"https://mcp.test","connected":false,"scopes":["read"],"require_approval_for_writes":true}],"can_manage":true}),
                "connect" => {
                    let uri = Url::parse(body["redirect_uri"].as_str().unwrap()).unwrap();
                    assert_eq!(uri.scheme(), "http");
                    assert_eq!(uri.host_str(), Some("127.0.0.1"));
                    assert!(uri.port().is_some_and(|p| p > 0));
                    assert_eq!(uri.path(), "/connector-callback");
                    assert!(uri.query().is_none() && uri.fragment().is_none());
                    tx.take().unwrap().send(uri).unwrap();
                    json!({"authorization_url":"https://login.test/start","state":"a+b"})
                }
                "callback" => {
                    assert!(body == json!({"state":"a+b","code":"test-code","iss":"https://issuer.test/"}));
                    json!({})
                }
                "policy" => {
                    assert_eq!(body, json!({"require_approval_for_writes":false}));
                    json!({})
                }
                _ => { assert_eq!(body,json!({})); json!({}) }
            }.to_string();
            let response = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}",
                reply.len()
            );
            stream
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        }
    });
    let result = client.list().await.unwrap();
    assert!(result.can_manage);
    let item = &result.connectors[0];
    assert!(item.expires_at.is_none() && item.require_approval_for_writes);
    client.connect(&item.id, async move |address| {
        assert!(address == "https://login.test/start");
        let uri = rx.await.unwrap();
        let host = format!("127.0.0.1:{}",uri.port().unwrap());
        tokio::spawn(async move {
            callback(&host, &host, "/connector-callback?state=a%2Bb&code=test-code&iss=https%3A%2F%2Fissuer.test%2F").await
        });
        Ok(())
    }).await.unwrap();
    client.policy(&item.id, false).await.unwrap();
    client.disconnect(&item.id).await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn connectors_host_and_org_authenticated_round_trip() {
    for org in [false, true] {
        timeout(Duration::from_secs(10), round_trip(org))
            .await
            .unwrap();
    }
}
