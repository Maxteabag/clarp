//! All entry points must end access before a slow stop is acknowledged.
use super::{hooks::Hooks, *};

async fn scim(s: &Server, owner: &str) -> String {
    let result = s
        .call(Method::POST, "/v1/auth/scim/token", owner, Value::Null, 201)
        .await;
    string(&result, "token").to_owned()
}

#[tokio::test]
async fn legacy_scim_false_must_end_access_instead_of_returning_a_false_success() {
    let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (id, access) = s.account("member", Role::Member);
    let key = scim(&s, &owner).await;
    let result = s
        .call(
            Method::PATCH,
            &format!("/scim/v2/Users/{id}"),
            &key,
            json!({"Operations": [{"op":"Replace","path":"active","value":"False"}]}),
            200,
        )
        .await;
    assert_eq!(result["active"], false);
    s.call(Method::GET, "/v1/me", &access, Value::Null, 401)
        .await;
    s.audit();
}

#[tokio::test]
async fn malformed_scim_deactivation_is_rejected_atomically() {
    let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (id, access) = s.account("member", Role::Member);
    let key = scim(&s, &owner).await;
    for invalid in [json!("disabled"), json!(0), json!(null), json!({})] {
        s.call(
            Method::PATCH,
            &format!("/scim/v2/Users/{id}"),
            &key,
            json!({"Operations": [
                {"op":"replace","path":"displayName","value":"not committed"},
                {"op":"replace","path":"active","value":invalid}
            ]}),
            400,
        )
        .await;
    }
    let me = s
        .call(Method::GET, "/v1/me", &access, Value::Null, 200)
        .await;
    assert_eq!(me["display_name"], "member");
    assert_eq!(
        s.count("SELECT count(*) FROM audit_log WHERE action='user_offboarded'"),
        0
    );
}

#[tokio::test]
async fn inactive_member_cannot_use_a_cached_bundle_or_create_another_host() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (uid, access) = s.account("member", Role::Member);
    s.provision(&access, 200).await;
    let grant = string(&hooks.calls()[0], "org_token").to_owned();
    let cached = || {
        s.state
            .http_client
            .get(format!("{}/v1/bundle", s.url))
            .bearer_auth(&grant)
    };
    let response = cached().send().await.unwrap();
    assert_eq!(response.status(), 200);
    let etag = response.headers()["etag"].clone();
    hooks.mode("stopping");
    let result = s.offboard(&owner, &uid, 200).await;
    assert_eq!(result["pending_stops"], 1);
    assert_eq!(s.provision(&access, 403).await["error"], "user_inactive");
    let response = cached().header("if-none-match", etag).send().await.unwrap();
    assert_eq!(response.status(), 403);
    assert!(response.headers().get("etag").is_none());
    assert_eq!(hooks.calls().len(), 1);
    s.bundle("invalid", 401).await;
    s.provision("invalid", 401).await;
    s.call(
        Method::PATCH,
        &format!("/v1/users/{uid}"),
        &owner,
        json!({"active":true}),
        200,
    )
    .await;
    s.bundle(&grant, 401).await;
    s.provision(&access, 401).await;
}

#[tokio::test]
async fn retrying_a_stop_preserves_one_immutable_receipt_for_the_actual_departure() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (actor, owner) = s.account("owner", Role::OrgOwner);
    let (uid, member) = s.account("member", Role::Member);
    s.provision(&member, 200).await;
    hooks.mode("stopping");
    let first = s.offboard(&owner, &uid, 200).await;
    assert_eq!(first["pending_stops"], 1);
    hooks.mode("");
    let again = s.offboard(&owner, &uid, 200).await;
    assert_eq!(again["pending_stops"], 0);
    assert_eq!(again["counts"]["hosts"], 0);
    assert_eq!(hooks.stops().len(), 1);
    let events = s
        .call(Method::GET, "/v1/audit", &owner, Value::Null, 200)
        .await;
    let entries: Vec<_> = events["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["action"] == "user_offboarded" && e["resource"] == uid)
        .collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["actor_user_id"], actor);
    assert_eq!(entries[0]["metadata"]["counts"], first["counts"]);
    assert_eq!(first["counts"]["sessions"], 1);
    assert_eq!(first["counts"]["host_tokens"], 1);
    s.audit();
}

#[tokio::test]
async fn offboard_does_not_accept_a_partial_or_creation_receipt_as_a_stop() {
    let hooks = Hooks::new().await;
    let s = hooks.serve().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (uid, departing) = s.account("member", Role::Member);
    let (_, staying) = s.account("other", Role::Member);
    let assigned = s.provision(&departing, 200).await;
    for response in ["created", "partial", "stopping"] {
        hooks.mode(response);
        let result = s.offboard(&owner, &uid, 200).await;
        assert_eq!(result["pending_stops"], 1, "{response}");
        assert_eq!(result["user"]["active"], false);
        s.call(Method::GET, "/v1/me", &departing, Value::Null, 401)
            .await;
        s.bundle(&staying, 200).await;
        assert!(hooks.stops().is_empty());
    }
    hooks.mode("");
    assert_eq!(s.offboard(&owner, &uid, 200).await["pending_stops"], 0);
    assert_eq!(hooks.stops()[0]["host_id"], assigned["host_id"]);
    s.audit();
}

#[tokio::test]
async fn offboard_rechecks_policy_writers_after_the_body_arrives() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (id, admin) = s.account("admin", Role::OrgAdmin);
    let group = s.invite(&owner, "colleague", &["team"]).await;
    s.join(&group, 200).await;
    let mut requests = vec![];
    for path in [
        "/v1/policies/org",
        "/v1/groups/team/policy",
        "/v1/groups/team/routing",
    ] {
        let mut stream = tokio::net::TcpStream::connect(s.url.trim_start_matches("http://"))
            .await
            .unwrap();
        let header = format!("PUT {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {admin}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n");
        stream.write_all(header.as_bytes()).await.unwrap();
        let mut interim = [0; 25];
        stream.read_exact(&mut interim).await.unwrap();
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
        requests.push(stream);
    }
    s.offboard(&owner, &id, 200).await;
    let mut statuses = vec![];
    for mut client in requests {
        client.write_all(b"{}").await.unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        statuses.push(response.split_whitespace().nth(1).unwrap().to_owned());
    }
    assert_eq!(statuses, ["401", "401", "401"]);
    assert_eq!(s.count("SELECT count(*) FROM audit_log WHERE action IN ('policy.org_update','policy.group_update','routing.group_update')"),0);
    s.audit();
}

#[tokio::test]
async fn offboard_empty_post_is_equivalent_to_an_empty_json_object() {
    let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (uid, member) = s.account("member", Role::Member);
    let url = format!("/v1/users/{uid}/offboard");
    let result = s.call(Method::POST, &url, &owner, Value::Null, 200).await;
    assert_eq!(result["user"]["active"], false);
    s.call(Method::GET, "/v1/me", &member, Value::Null, 401)
        .await;
    s.audit();
}

#[tokio::test]
async fn offboard_accepts_scim_core_urn_and_case_insensitive_active() {
    for update in [
        json!({"Operations":[{"op":"replace","path":"urn:ietf:params:scim:schemas:core:2.0:User:active","value":false}]}),
        json!({"operations":[{"op":"Replace","value":{"Active":false}}]}),
        json!({"ACTIVE":false}),
    ] {
        let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
        let (_, owner) = s.account("owner", Role::OrgOwner);
        let (uid, member) = s.account("member", Role::Member);
        let key = scim(&s, &owner).await;
        let path = format!("/scim/v2/Users/{uid}");
        let result = s.call(Method::PATCH, &path, &key, update, 200).await;
        assert_eq!(result["active"], false);
        s.call(Method::GET, "/v1/me", &member, Value::Null, 401)
            .await;
        s.audit();
    }
}

#[tokio::test]
async fn three_retirement_paths_revoke_all_sessions_before_a_confirmed_stop() {
    for path in ["offboard", "patch", "scim"] {
        let hooks = Hooks::new().await;
        let s = hooks.serve().await;
        let (actor, owner) = s.account("owner", Role::OrgOwner);
        let (_, survivor) = s.account("peer", Role::Member);
        let first = s
            .join(&s.invite(&owner, "person", &["team"]).await, 200)
            .await;
        let second = s.join(&s.invite(&owner, "PERSON", &[]).await, 200).await;
        let id = string(&first["user"], "id");
        assert_eq!(second["user"]["id"], id);
        let a = string(&first, "access_token");
        let b = string(&second, "access_token");
        let assignment = s.provision(a, 200).await;
        let grant = string(&hooks.calls()[0], "org_token").to_owned();
        let pending = s.invite(&owner, "Person", &[]).await;
        let unrelated = s.invite(&owner, "unrelated", &[]).await;
        let scim_key = scim(&s, &owner).await;
        hooks.mode("stopping");
        let response = match path {
            "offboard" => s.offboard(&owner, id, 200).await,
            "patch" => {
                s.call(
                    Method::PATCH,
                    &format!("/v1/users/{id}"),
                    &owner,
                    json!({"active":false}),
                    200,
                )
                .await
            }
            _ => {
                s.call(
                    Method::PATCH,
                    &format!("/scim/v2/Users/{id}"),
                    &scim_key,
                    json!({"Operations":[{"op":"Replace","path":"active","value":false}]}),
                    200,
                )
                .await
            }
        };
        if path == "scim" {
            assert_eq!(response["active"], false);
        } else {
            assert_eq!(response["pending_stops"], 1);
            assert_eq!(response["user"]["active"], false);
        }
        assert_eq!(
            s.count("SELECT count(*) FROM managed_hosts WHERE disabled=1 AND host_token_enc=''"),
            1
        );
        assert_eq!(
            s.count("SELECT count(*) FROM host_jobs WHERE phase='stopping'"),
            1
        );
        for token in [a, b, &grant] {
            s.provision(token, 403).await;
            s.bundle(token, 403).await;
            s.usage(token, id, 401).await;
            s.call(Method::GET, "/v1/me", token, Value::Null, 401).await;
        }
        for session in [&first, &second] {
            s.call(
                Method::POST,
                "/v1/auth/refresh",
                "",
                json!({"refresh_token":session["refresh_token"]}),
                401,
            )
            .await;
        }
        s.join(&pending, 403).await;
        s.join(&unrelated, 200).await;
        s.bundle(&survivor, 200).await;
        let audit = s
            .call(Method::GET, "/v1/audit", &owner, Value::Null, 200)
            .await;
        let entry = audit["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["action"] == "user_offboarded")
            .unwrap();
        let metadata = &entry["metadata"];
        assert_eq!(metadata["target"], id);
        if path == "scim" {
            assert_eq!(metadata["actor"], "scim");
            assert_eq!(metadata["scim_issuer"], actor);
        } else {
            assert_eq!(metadata["actor"], actor);
            assert_eq!(metadata["counts"], response["counts"]);
        }
        for (name, count) in [
            ("sessions", 2),
            ("devices", 2),
            ("tokens", 5),
            ("host_tokens", 1),
            ("hosts", 1),
            ("invites", 1),
        ] {
            assert_eq!(metadata["counts"][name], count, "{path} {name}");
        }
        hooks.mode("");
        assert_eq!(s.offboard(&owner, id, 200).await["pending_stops"], 0);
        assert_eq!(hooks.stops().len(), 1);
        assert_eq!(hooks.stops()[0]["host_id"], assignment["host_id"]);
        s.call(
            Method::PATCH,
            &format!("/v1/users/{id}"),
            &owner,
            json!({"active":true}),
            200,
        )
        .await;
        for old in [a, b, &grant] {
            s.bundle(old, 401).await;
        }
        s.join(&pending, 410).await;
        assert_eq!(
            s.count("SELECT count(*) FROM audit_log WHERE action='user_offboarded'"),
            1
        );
        s.audit();
    }
}

#[tokio::test]
async fn contradictory_or_unsupported_scim_transitions_do_not_change_state() {
    let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (uid, member) = s.account("member", Role::Member);
    let key = scim(&s, &owner).await;
    for patch in [
        json!({"Operations":[{"op":"replace","path":"active","value":false},{"op":"replace","path":"active","value":true}]}),
        json!({"Operations":[{"op":"remove","path":"active","value":false}]}),
        json!({"operations":[{"op":"add","path":"active"}]}),
        json!({"active":false,"operations":[{"op":"replace","value":{"active":true}}]}),
        json!({"Operations":[{"op":"replace","path":"other:active","value":false}]}),
    ] {
        s.call(
            Method::PATCH,
            &format!("/scim/v2/Users/{uid}"),
            &key,
            patch,
            400,
        )
        .await;
    }
    s.bundle(&member, 200).await;
    assert_eq!(
        s.count("SELECT count(*) FROM audit_log WHERE action='user_offboarded'"),
        0
    );
}

#[tokio::test]
async fn offboard_does_not_parse_missing_content_type_as_a_bodyless_command() {
    let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (id, token) = s.account("member", Role::Member);
    let url = format!("{}/v1/users/{id}/offboard", s.url);
    let result = s
        .state
        .http_client
        .post(url)
        .bearer_auth(&owner)
        .body(r#"{"active":true}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), 415);
    s.bundle(&token, 200).await;
}

#[tokio::test]
async fn offboard_rejects_arrays_and_other_non_commands_without_ending_access() {
    let s = Server::start(AppState::new_in_memory("Example").unwrap()).await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (uid, member) = s.account("member", Role::Member);
    for body in [json!([]), json!(null), json!(false), json!({"active":true})] {
        let result = s
            .state
            .http_client
            .post(format!("{}/v1/users/{uid}/offboard", s.url))
            .bearer_auth(&owner)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            result.status(),
            422,
            "unexpected command accepted for {body}"
        );
        s.bundle(&member, 200).await;
    }
    assert_eq!(
        s.count("SELECT count(*) FROM audit_log WHERE action='user_offboarded'"),
        0
    );
}
