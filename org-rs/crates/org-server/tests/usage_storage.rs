//! Two independent connections on one upgraded database, with requests racing over TCP.
use org_core::{
    create_test_user_and_token, now_ms, random_token_hex, sha256_hex, verify_audit_chain, AppState,
    Role,
};
use reqwest::{Client, StatusCode};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::{fs, path::PathBuf, sync::Arc};
use tokio::{net::TcpListener, sync::Barrier, task::JoinSet};

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

async fn serve(state: AppState) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, org_server::build_app(state))
            .await
            .unwrap()
    });
    format!("http://{address}/v1/usage")
}

async fn race(urls: &[String; 2], host: &str, uid: &str, duplicate: bool) -> Vec<u16> {
    let gate = Arc::new(Barrier::new(8));
    let mut writers = JoinSet::new();
    let client = Client::builder().no_proxy().build().unwrap();
    for i in 0..8 {
        let id = if duplicate {
            "same".to_owned()
        } else {
            format!("req-{i}")
        };
        let request = client
            .post(format!("{}/events", urls[i % 2]))
            .bearer_auth(host)
            .json(
                &json!({"event_id":id,"user_id":uid,"service":"stt","input_units":1,
                "output_units":2,"cached_units":0,"cost_usd":0.000001,"cost_nok":0.00002}),
            );
        let gate = gate.clone();
        writers.spawn(async move {
            gate.wait().await;
            request.send().await.unwrap().status().as_u16()
        });
    }
    let mut codes = Vec::new();
    while let Some(result) = writers.join_next().await {
        codes.push(result.unwrap());
    }
    codes.sort();
    codes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn migrate_race_reopen_and_verify() {
    let dir = TestDir(std::env::temp_dir().join(format!("org-usage-{}", random_token_hex(16))));
    fs::create_dir(&dir.0).unwrap();
    let db = dir.0.join("org.db");
    // Legacy tables with synthetic data, before the usage migration.
    let legacy = Connection::open(&db).unwrap();
    legacy.execute_batch(
        "CREATE TABLE org_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
         INSERT INTO org_meta VALUES ('org_id','prior-org');
         CREATE TABLE users(id TEXT PRIMARY KEY,email TEXT NOT NULL UNIQUE,
            display_name TEXT NOT NULL,role TEXT NOT NULL,active INTEGER NOT NULL DEFAULT 1,
            external_id TEXT,created_at INTEGER NOT NULL);
         INSERT INTO users VALUES ('legacy','legacy@example.invalid','Legacy','member',1,NULL,123);"
    ).unwrap();
    drop(legacy);
    let open = || AppState::open(&dir.0, None, None).unwrap().0;
    let state = open();
    assert_eq!(state.org_id, "prior-org");
    let host = random_token_hex(32);
    state
        .db
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO tokens(token_hash,kind,user_id,host_id,expires_at,created_at)
             VALUES (?1,'host','legacy','test-host',?2,?3)",
                params![sha256_hex(host.as_bytes()), now_ms() + 60_000, now_ms()],
            )?;
            Ok(())
        })
        .unwrap();
    let (_, admin) = create_test_user_and_token(
        &state,
        "owner@example.invalid",
        "Owner",
        Role::OrgOwner,
        &[],
        &[],
    )
    .unwrap();
    let client = state.http_client.clone();
    let urls = [serve(state).await, serve(open()).await];
    for cap in [0.5, 0.000003] {
        let response = client
            .put(format!("{}/budgets", urls[0]))
            .bearer_auth(&admin)
            .json(&json!({"user_id":"legacy","monthly_usd":cap,"enforcement":"hard"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(
        race(&urls, &host, "legacy", true).await,
        [200, 200, 200, 200, 200, 200, 200, 201]
    );
    assert_eq!(
        race(&urls, &host, "legacy", false).await,
        [201, 201, 429, 429, 429, 429, 429, 429]
    );
    let reopened = open();
    assert_eq!(reopened.org_id, "prior-org");
    assert_eq!(
        reopened.db.with_conn(verify_audit_chain).unwrap(),
        (true, 11)
    );
    let url = serve(reopened).await;
    let list: Value = client
        .get(format!("{url}/budgets"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        list["budgets"],
        json!([{"user_id":"legacy","group_slug":null,
        "enforcement":"hard","monthly_usd":0.000003,"spent_usd":0.000003,"exceeded":true}])
    );
    let summary: Value = client
        .get(format!("{url}/summary"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        summary["rows"],
        json!([{"user_id":"legacy","group_slug":null,"service":"stt",
        "input_units":3,"output_units":6,"cached_units":0,"cost_usd":0.000003,"cost_nok":0.00006}])
    );
}
