use org_core::{create_test_user_and_token, verify_audit_chain, AppState, Role};
use reqwest::Method;
use serde_json::{json, Value};

struct Server {
    state: AppState,
    url: String,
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
        let url = format!("http://{}", listener.local_addr().unwrap());
        let app = org_server::build_app(state.clone());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { state, url, task }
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

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        token: &str,
        body: Value,
        status: u16,
    ) -> Value {
        let mut request = self
            .state
            .http_client
            .request(method.clone(), format!("{}{path}", self.url));
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status().as_u16(), status, "{method} {path}");
        response.json().await.unwrap_or(Value::Null)
    }

    async fn invite(&self, owner: &str, name: &str, groups: &[&str]) -> Value {
        self.call(Method::POST, "/v1/invites", owner,
            json!({"email":format!("{name}@example.test"),"display_name":name,"role":"member","groups":groups}), 201).await
    }

    async fn join(&self, invite: &Value, status: u16) -> Value {
        self.call(
            Method::POST,
            "/v1/auth/join",
            "",
            json!({"code":invite["code"],"device_name":"test-device"}),
            status,
        )
        .await
    }

    fn count(&self, sql: &str) -> i64 {
        self.state
            .db
            .with_conn(|c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .unwrap()
    }

    fn audit(&self) {
        let (valid, len) = self.state.db.with_conn(verify_audit_chain).unwrap();
        assert!(valid && len > 0);
    }
}

fn string<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap()
}

#[tokio::test]
async fn reactivation_cannot_recover_old_personal_host_bearer() {
    let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let invite = s.invite(&owner, "direct", &[]).await;
    let member = s.join(&invite, 200).await;
    let id = string(&member["user"], "id");
    s.call(Method::POST, "/v1/managed-hosts", &owner, json!({
        "id":"direct","user_id":id,"host_name":"direct","host_url":"https://direct.example.test",
        "host_token":"old-owner-bearer"
    }), 201).await;
    s.call(
        Method::POST,
        "/v1/me/host",
        string(&member, "access_token"),
        json!({}),
        200,
    )
    .await;
    for active in [false, true] {
        s.call(
            Method::PATCH,
            &format!("/v1/users/{id}"),
            &owner,
            json!({"active":active}),
            200,
        )
        .await;
    }
    let fresh = s.join(&s.invite(&owner, "direct", &[]).await, 200).await;
    s.call(
        Method::POST,
        "/v1/me/host",
        string(&fresh, "access_token"),
        json!({}),
        404,
    )
    .await;
    assert_eq!(
        s.count("SELECT count(*) FROM managed_hosts WHERE disabled=1 AND host_token_enc=''"),
        1
    );
    s.audit();
}

#[path = "lifecycle_http/hooks.rs"]
mod hooks;
#[path = "lifecycle_http/pilot.rs"]
mod pilot;
#[path = "lifecycle_http/races.rs"]
mod races;

impl Server {
    async fn provision(&self, token: &str, status: u16) -> Value {
        self.call(Method::POST, "/v1/me/host", token, json!({}), status)
            .await
    }

    async fn offboard(&self, token: &str, user: &str, status: u16) -> Value {
        self.call(
            Method::POST,
            &format!("/v1/users/{user}/offboard"),
            token,
            json!({}),
            status,
        )
        .await
    }

    async fn enable_managed_routing(&self, owner: &str) {
        self.call(
            Method::PUT,
            "/v1/routing/org",
            owner,
            json!({"managed_mode":true, "allow_raw_models":false}),
            200,
        )
        .await;
    }

    async fn grant(&self, owner: &str, ids: &[&str]) {
        self.call(
            Method::PUT,
            "/v1/groups/team/raw-models",
            owner,
            json!({"allow_raw_models":!ids.is_empty(),"user_ids":ids}),
            200,
        )
        .await;
    }

    async fn bundle(&self, token: &str, status: u16) -> Value {
        self.call(Method::GET, "/v1/bundle", token, Value::Null, status)
            .await
    }

    async fn usage(&self, token: &str, id: &str, status: u16) {
        self.call(
            Method::POST,
            "/v1/usage/events",
            token,
            json!({
                "event_id":uuid::Uuid::new_v4().to_string(),"user_id":id,
                "service":"llm","input_units":1,"output_units":1,
                "cached_units":0,"cost_usd":0.01,"cost_nok":0.1
            }),
            status,
        )
        .await;
    }

    fn sql(&self, statement: &str) {
        self.state
            .db
            .write(|conn| Ok(conn.execute_batch(statement)?))
            .unwrap();
    }
}

#[path = "lifecycle_http/identity.rs"]
mod identity;

#[path = "lifecycle_http/deferred.rs"]
mod deferred;

#[path = "lifecycle_http/complete.rs"]
mod complete;
