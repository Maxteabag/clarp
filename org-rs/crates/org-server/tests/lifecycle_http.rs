use org_core::{AppState, Role, create_test_user_and_token, verify_audit_chain};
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
        create_test_user_and_token(&self.state, &format!("{name}@example.test"), name,
            role, &[], &[]).unwrap()
    }

    async fn call(&self, method: reqwest::Method, path: &str, token: &str, body: Value, status: u16) -> Value {
        let mut request = self.state.http_client.request(method.clone(), format!("{}{path}", self.url));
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
        self.call(Method::POST, "/v1/auth/join", "",
            json!({"code":invite["code"],"device_name":"test-device"}), status).await
    }

    fn count(&self, sql: &str) -> i64 {
        self.state.db.with_conn(|c| Ok(c.query_row(sql, [], |r| r.get(0))?)).unwrap()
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
    s.call(Method::POST, "/v1/me/host", string(&member,"access_token"), json!({}), 200).await;
    for active in [false,true] {
        s.call(Method::PATCH, &format!("/v1/users/{id}"), &owner, json!({"active":active}), 200).await;
    }
    let fresh = s.join(&s.invite(&owner, "direct", &[]).await, 200).await;
    s.call(Method::POST, "/v1/me/host", string(&fresh,"access_token"), json!({}), 404).await;
    assert_eq!(s.count("SELECT count(*) FROM managed_hosts WHERE disabled=1 AND host_token_enc=''"),1);
    s.audit();
}
