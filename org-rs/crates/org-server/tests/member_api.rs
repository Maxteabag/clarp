use org_core::{create_test_user_and_token, AppState, Role};
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};

struct Server {
    state: AppState,
    base: String,
    client: Client,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start(state: AppState) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = org_server::build_app(state.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            state,
            base,
            client: Client::builder().no_proxy().build().unwrap(),
            task,
        }
    }

    fn account(&self, name: &str, role: Role) -> (String, String) {
        create_test_user_and_token(
            &self.state,
            &format!("{name}@example.test"),
            name,
            role,
            &[],
            &[],
        )
        .unwrap()
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut request = self.client.request(method, format!("{}{path}", self.base));
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let bytes = response.bytes().await.unwrap();
        let data = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| json!("non-JSON response"))
        };
        (status, data)
    }

    async fn expect(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Value,
        status: u16,
    ) -> Value {
        let (actual, data) = self.request(method.clone(), path, token, body).await;
        assert_eq!(
            actual.as_u16(),
            status,
            "{method} {path} {:?}",
            data.get("error")
        );
        data
    }
}

#[tokio::test]
async fn scim_cannot_disable_the_only_owner() {
    let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
    let (id, owner) = s.account("owner", Role::OrgOwner);
    let token = s
        .expect(
            Method::POST,
            "/v1/auth/scim/token",
            &owner,
            Value::Null,
            201,
        )
        .await;
    s.expect(
        Method::PATCH,
        &format!("/scim/v2/Users/{id}"),
        token["token"].as_str().unwrap(),
        json!({"active":false,"displayName":"changed"}),
        409,
    )
    .await;
    let me = s
        .expect(Method::GET, "/v1/me", &owner, Value::Null, 200)
        .await;
    assert_eq!(me["display_name"], "owner");
}

#[path = "member_api/concurrency.rs"]
mod concurrency;
#[path = "member_api/invitations.rs"]
mod invitations;
#[path = "member_api/management.rs"]
mod management;

impl Server {
    async fn memory() -> Self {
        Self::start(AppState::new_in_memory("Example").unwrap()).await
    }

    async fn invite(&self, token: &str, name: &str, role: &str, groups: &[&str]) -> Value {
        self.expect(Method::POST, "/v1/invites", token,
            json!({"email":format!("{name}@example.test"),"display_name":name,"role":role,"groups":groups}),
            201).await
    }

    async fn join(&self, invite: &Value, expected: u16) -> Value {
        self.expect(
            Method::POST,
            "/v1/auth/join",
            "",
            join_body(invite),
            expected,
        )
        .await
    }

    async fn list(&self, key: &str, token: &str) -> Vec<Value> {
        let body = self
            .expect(Method::GET, &format!("/v1/{key}"), token, Value::Null, 200)
            .await;
        body[key].as_array().unwrap().clone()
    }

    async fn patch(&self, token: &str, id: &str, body: Value, expected: u16) -> Value {
        self.expect(
            Method::PATCH,
            &format!("/v1/users/{id}"),
            token,
            body,
            expected,
        )
        .await
    }

    async fn scim(&self, owner: &str) -> String {
        let reply = self
            .expect(Method::POST, "/v1/auth/scim/token", owner, Value::Null, 201)
            .await;
        reply["scim_token"].as_str().unwrap().to_string()
    }

    fn sql(&self, sql: &str) {
        self.state
            .db
            .with_conn(|c| Ok(c.execute_batch(sql)?))
            .unwrap();
    }

    fn count(&self, sql: &str) -> i64 {
        self.state
            .db
            .with_conn(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .unwrap()
    }

    fn audit(&self) {
        let (valid, entries) = self
            .state
            .db
            .with_conn(org_core::verify_audit_chain)
            .unwrap();
        assert!(valid && entries > 0);
    }
}

fn join_body(invite: &Value) -> Value {
    json!({"code":invite["code"],"device_name":"example"})
}

fn invite_path(invite: &Value) -> String {
    format!("/v1/invites/{}", invite["invite_id"].as_str().unwrap())
}

fn find<'a>(items: &'a [Value], id: &Value) -> &'a Value {
    items.iter().find(|v| v["id"] == *id).unwrap()
}

struct Disk(std::path::PathBuf);
impl Disk {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("org-member-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    async fn open(&self) -> Server {
        let (state, _) = AppState::open(&self.0, Some("Example"), Some("test-only")).unwrap();
        Server::start(state).await
    }
}
impl Drop for Disk {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

#[path = "sharing/mod.rs"]
mod sharing;
