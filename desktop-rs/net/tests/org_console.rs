//! Scripted organization endpoints. Each response requires exactly one authenticated request.
use clarp_core::org_client::console::{Change, Enforcement, Invite, Target, share_link};
use clarp_core::org_client::{OrgApiBuilder, parse_org_join_link};
use clarp_net::org::OrgHttpClient;
use clarp_net::org_console::Failure;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

#[test]
fn legacy_link_preserves_join_destination() {
    let join =
        parse_org_join_link("clarp://org-join?org_id=a&code=a%2Bb&url=https%3A%2F%2Forg.test%2Fp");
    assert_eq!(join.code, "a+b");
    assert_eq!(join.server_url.as_deref(), Some("https://org.test/p"));
}

type Exchange = (&'static str, Value, u16, Value);

async fn fixture(script: Vec<Exchange>) -> (OrgHttpClient, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = OrgHttpClient::new(
        format!("http://{}/prefix/", listener.local_addr().unwrap()),
        "test-session",
    );
    let server = tokio::spawn(async move {
        for (route, request, status, response) in script {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(
                line,
                format!("{} HTTP/1.1\r\n", route.replace(" /", " /prefix/"))
            );
            let mut size = 0;
            let mut auth = Vec::new();
            loop {
                line.clear();
                assert!(stream.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.trim().split_once(':').unwrap();
                match name.to_lowercase().as_str() {
                    "content-length" => size = value.trim().parse().unwrap(),
                    "authorization" => auth.push(value.trim().to_owned()),
                    _ => {}
                }
            }
            assert_eq!(auth, ["Bearer test-session"]);
            let mut body = vec![0; size];
            stream.read_exact(&mut body).await.unwrap();
            let actual = if size == 0 {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            assert_eq!(actual, request);
            let data = if status == 204 {
                String::new()
            } else {
                response.to_string()
            };
            let reply = format!(
                "HTTP/1.1 {status} test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{data}",
                data.len()
            );
            stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    });
    (client, server)
}

#[tokio::test]
async fn directory_still_reads_only_legacy_fields() {
    let (client, server) = fixture(vec![(
        "GET /v1/users",
        Value::Null,
        200,
        json!({"users":[{"id":"u","display_name":"Sky","role":"member"}]}),
    )])
    .await;
    let users = client.list_users().await.unwrap();
    assert_eq!(users[0].id, "u");
    assert!(users[0].active);
    server.await.unwrap();
}

#[tokio::test]
async fn members_and_invitations() {
    let user = json!({"id":"u","email":"u@example.test","display_name":"Sky","role":"member",
        "active":false,"created_at":1,"groups":["tools"],"managed_host_id":"h","managed_host_name":"Blue"});
    let invitation =
        json!({"email":"u@example.test","display_name":"Sky","role":"member","groups":["tools"]});
    let (client, server) = fixture(vec![
        ("GET /v1/users", Value::Null, 200, json!({"users":[user]})),
        ("POST /v1/invites", invitation, 201, json!({"invite_id":"i","code":"a+b&c","join_url":"pod://org-join?org_id=a&code=x&url=https://wrong.test&url=bad"})),
        ("GET /v1/invites", Value::Null, 200, json!({"invites":[{"id":"i","status":"pending","expires_at":99,
            "email":"u@example.test","display_name":"Sky","role":"member","groups":["tools"]}]})),
        ("DELETE /v1/invites/i%2Ftest", Value::Null, 204, Value::Null),
        ("PATCH /v1/users/u", json!({"active":false}), 200, json!({"user":user})),
        ("PATCH /v1/users/u", json!({"role":"member"}), 200, json!({"user":user})),
    ]).await;
    let members = client.members().await.unwrap();
    assert!(!members[0].active);
    assert_eq!(members[0].host_name.as_deref(), Some("Blue"));
    let mut invite = Invite {
        email: "u@example.test".into(),
        name: "Sky".into(),
        role: "org_owner".into(),
        groups: vec!["tools".into()],
        rooms: vec![],
    };
    assert!(matches!(
        client.invite(&invite, "a").await,
        Err(Failure::Invalid)
    ));
    assert!(
        client
            .create_invite(&invite.email, &invite.name, "org_owner", &[], &[], 3600)
            .await
            .is_err()
    );
    invite.role = "member".into();
    let created = client.invite(&invite, "a").await.unwrap();
    assert_eq!(created.join_url.matches("url=").count(), 1);
    let parsed = parse_org_join_link(&created.join_url);
    assert_eq!(parsed.code, "a+b&c");
    assert!(parsed.server_url.unwrap().ends_with("/prefix"));
    assert_eq!(client.invitations().await.unwrap()[0].expires_at, 99);
    client.revoke_invitation("i/test").await.unwrap();
    assert!(
        !client
            .change_member("u", Change::Active(false))
            .await
            .unwrap()
            .active
    );
    client
        .change_member("u", Change::Role("member".into()))
        .await
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn budgets_are_single_target_and_zero_is_real() {
    let budget = json!({"user_id":null,"group_slug":"tools","monthly_usd":0,"spent_usd":1.5,"enforcement":"hard","exceeded":true});
    let rows: Vec<_> = ["llm","live_voice","tts","stt"].map(|service| json!({
        "service":service,"user_id":"u","group_slug":null,"input_units":5000000000_i64,"output_units":2,
        "cached_units":1,"cost_usd":0.005,"cost_nok":0.05})).into();
    let (client, server) = fixture(vec![
        ("GET /v1/usage/summary?window=30d", Value::Null, 200, json!({"rows":rows})),
        ("GET /v1/usage/budgets", Value::Null, 200, json!({"budgets":[budget]})),
        ("PUT /v1/usage/budgets", json!({"group_slug":"tools","monthly_usd":0.0,"enforcement":"hard"}), 200, json!({"budget":budget})),
        ("PUT /v1/usage/budgets", json!({"user_id":"u","monthly_usd":3.5,"enforcement":"soft"}), 200,
            json!({"budget":{"user_id":"u","group_slug":null,"monthly_usd":3.5,"spent_usd":0,"enforcement":"soft","exceeded":false}})),
        ("GET /v1/usage/budgets", Value::Null, 403, json!({"error":"forbidden"})),
        ("GET /v1/users", Value::Null, 401, json!({})),
        ("GET /v1/usage/budgets", Value::Null, 200, json!({"budgets":[{"user_id":"u","group_slug":"tools"}]})),
    ]).await;
    let usage = client.usage().await.unwrap();
    assert_eq!(usage.len(), 4);
    assert_eq!(usage[1].input, 5000000000);
    assert!(client.budgets().await.unwrap()[0].exceeded);
    let group = Target::Group("tools".into());
    for invalid in [f64::NAN, -1.0, f64::INFINITY] {
        assert_eq!(
            client
                .put_budget(&group, invalid, Enforcement::Hard)
                .await
                .unwrap_err(),
            Failure::Invalid
        );
    }
    let saved = client
        .put_budget(&group, 0., Enforcement::Hard)
        .await
        .unwrap();
    assert_eq!(saved.monthly, 0.);
    client
        .put_budget(&Target::User("u".into()), 3.5, Enforcement::Soft)
        .await
        .unwrap();
    assert_eq!(client.budgets().await.unwrap_err(), Failure::Denied);
    assert_eq!(client.members().await.unwrap_err(), Failure::Denied);
    assert_eq!(client.budgets().await.unwrap_err(), Failure::Invalid);
    server.await.unwrap();
}

#[test]
fn link_does_not_copy_server_credentials_and_round_trips_a_prefix() {
    for base in [
        "https://user:password@org.test",
        "https://org.test/?token=fixture",
        "file:///tmp",
        "https://org.test/#detail",
        "",
    ] {
        assert!(share_link(base, "team", "code").is_none());
    }
    let url = share_link("https://org.test/prefix%20a/", "a&b", "once #2").unwrap();
    let join = parse_org_join_link(&url);
    assert_eq!(join.org_id.as_deref(), Some("a&b"));
    assert_eq!(join.code, "once #2");
    assert_eq!(
        join.server_url.as_deref(),
        Some("https://org.test/prefix%20a")
    );
}

#[test]
fn invalid_requests_never_leave_the_client() {
    let api = OrgApiBuilder::new("https://org.test", " ");
    assert!(
        api.console_request("GET", "/v1/users", None, None)
            .is_none()
    );
    let api = OrgApiBuilder::new("https://org.test", "test");
    for segment in ["", ".", ".."] {
        assert!(
            api.console_request("DELETE", "/v1/invites", Some(segment), None)
                .is_none()
        );
    }
    assert!(
        Target::Group(String::new())
            .body(5., Enforcement::Soft)
            .is_none()
    );
    assert!(Change::Role("unknown".into()).body().is_none());
}

#[tokio::test]
async fn offboard_posts_empty_object_to_one_encoded_user_and_checks_status() {
    let (client, server) = fixture(vec![
        (
            "POST /v1/users/a%2Fb/offboard",
            json!({}),
            200,
            json!({"extra": "ignored"}),
        ),
        ("POST /v1/users/u/offboard", json!({}), 403, json!({})),
        (
            "POST /v1/users/u/offboard",
            json!({}),
            409,
            json!({"error":"last_owner"}),
        ),
    ])
    .await;
    for id in ["", ".", ".."] {
        assert_eq!(client.offboard_member(id).await, Err(Failure::Invalid));
    }
    client.offboard_member("a/b").await.unwrap();
    assert_eq!(client.offboard_member("u").await, Err(Failure::Denied));
    assert_eq!(client.offboard_member("u").await, Err(Failure::Unavailable));
    server.await.unwrap();
}

#[tokio::test]
async fn managed_host_waits_only_for_an_explicit_pending_assignment() {
    let route = "POST /v1/me/host";
    let (client, server) = fixture(vec![
        (route, json!({}), 503, json!({"error":"host_preparing"})),
        (
            route,
            json!({}),
            200,
            json!({"host_name":"Workspace",
            "host_url":"https://desktop.example.test", "session_token":"new-owner"}),
        ),
    ])
    .await;
    let host = client.provision_my_host().await.unwrap();
    assert_eq!(host.host_name, "Workspace");
    assert_eq!(host.session_token, "new-owner");
    server.await.unwrap();

    for (status, code) in [(503, "outage"), (403, "host_preparing")] {
        let (client, server) =
            fixture(vec![(route, json!({}), status, json!({"error":code}))]).await;
        let error = client.provision_my_host().await.unwrap_err();
        assert!(
            error.contains(code) || error.contains(&status.to_string()),
            "{error}"
        );
        server.await.unwrap();
    }
}
