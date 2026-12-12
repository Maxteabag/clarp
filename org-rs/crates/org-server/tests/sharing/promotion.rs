use super::*;

#[tokio::test]
async fn unconsented_sensitive_and_malformed_drafts_never_enter_storage_or_errors() {
    let s = Server::memory().await;
    let (_, member) = s.person("member", "ops", false);
    let revision = s.state.current_policy_revision().unwrap();
    let mut no = draft("group:ops");
    no["consent"] = json!(false);
    assert_eq!(
        s.post(PROPOSALS, &member, no, 400).await["error"],
        "consent_required"
    );
    for (field, input) in [
        ("content", "Contact mail@example.test"),
        ("content", "Call +1 555 123 9876"),
        ("content", concat!("-----BEGIN ", "TEST PRIVATE KEY-----")),
        ("content", "Token: topsecret"),
        ("content", "pod_at_deadbeef"),
        ("content", "select 10.23.45.67"),
        ("content", "Alice Example"),
        ("content", "Bearer hidden"),
        (
            "content",
            "---\nname: release-check\ndescription: secret@example.test\n---\nread",
        ),
        ("content", "employee id: A12"),
        ("name", "token-abc"),
        ("name", "../../oops"),
        ("description", "pod_ht_test1234"),
        ("version", "pod_rt_hidden"),
        ("version", "123.45.6789"),
        ("scope", "personal:other"),
    ] {
        let mut d = draft("group:ops");
        d[field] = json!(input);
        let failure = s.post(PROPOSALS, &member, d, 400).await;
        assert!(!failure.to_string().contains(input));
    }
    for field in [
        "transcript",
        "person@example.test",
        "proposer_id",
        "chat_id",
        "approved",
    ] {
        let mut d = draft("group:ops");
        d[field] = json!("hidden");
        let failure = s.post(PROPOSALS, &member, d, 422).await;
        assert!(!failure.to_string().contains(field));
        assert!(!failure.to_string().contains("hidden"));
    }
    assert_eq!(s.count("SELECT count(*) FROM skill_proposals"), 0);
    assert_eq!(s.count("SELECT count(*) FROM skills"), 0);
    assert_eq!(s.count("SELECT count(*) FROM audit_log"), 0);
    assert_eq!(s.state.current_policy_revision().unwrap(), revision);
}

#[tokio::test]
async fn signed_bundle_requires_both_active_group_membership_and_explicit_opt_in() {
    let s = Server::memory().await;
    let (_, author) = s.person("author", "ops", false);
    let (peer_id, peer) = s.person("peer", "ops", false);
    let (admin_id, admin) = s.person("admin", "ops", true);
    let (_, other) = s.person("other", "finance", true);
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (_, guest) = s.account("guest", Role::ExternalGuest);
    let peer_host = s.enrolled(&peer_id);
    let admin_host = s.enrolled(&admin_id);
    for token in [&other, &guest, &admin_host] {
        s.post(PROPOSALS, token, draft("group:ops"), 403).await;
        s.expect(
            Method::PUT,
            SUBSCRIPTIONS,
            token,
            json!({"scope":"group:ops","enabled":true}),
            403,
        )
        .await;
    }
    s.consent(&peer, "group:ops", true).await;
    s.consent(&other, "group:finance", true).await;
    let before = s
        .client
        .get(format!("{}/v1/bundle", s.base))
        .bearer_auth(&peer_host)
        .send()
        .await
        .unwrap();
    let etag = before.headers()["etag"].clone();
    let rev = s.state.current_policy_revision().unwrap();
    let pending = s.post(PROPOSALS, &author, draft("group:ops"), 201).await;
    s.post(PROPOSALS, &author, draft("group:ops"), 409).await;
    assert_eq!(pending["status"], "pending");
    assert!(pending["content"]
        .as_str()
        .unwrap()
        .starts_with("---\nname: release-check"));
    for reader in [&author, &owner, &admin] {
        assert_eq!(s.get(PROPOSALS, reader).await["proposals"][0], pending);
    }
    for reader in [&peer, &other] {
        assert_eq!(s.get(PROPOSALS, reader).await["proposals"], json!([]));
    }
    assert_eq!(s.bundle(&peer_host).await["skills"], json!([]));
    let path = review(&pending, "approve");
    for forbidden in [&peer, &author, &other, &admin_host] {
        s.post(&path, forbidden, json!({}), 403).await;
    }
    s.post(&path, &admin, json!({"scope":"org"}), 400).await;
    let approved = s.post(&path, &admin, json!({}), 200).await;
    assert_eq!(approved["policy_revision"], rev + 1);
    s.post(&path, &admin, json!({}), 409).await;
    let fresh = s
        .client
        .get(format!("{}/v1/bundle", s.base))
        .bearer_auth(&peer_host)
        .header("If-None-Match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(fresh.status(), 200);
    assert_ne!(fresh.headers()["etag"], etag);
    for token in [&peer, &peer_host] {
        let b = s.bundle(token).await;
        let skill = &b["skills"][0];
        assert_eq!(skill["id"], approved["skill_id"]);
        assert_eq!(skill["scope"], "group:ops");
        assert_eq!(skill["content"], pending["content"]);
        assert_eq!(
            skill["sha256"],
            sha256_hex(skill["content"].as_str().unwrap().as_bytes())
        );
        assert_eq!(skill["policy"], "approved");
        assert_eq!(skill["enabled"], true);
    }
    for token in [&other, &author, &owner, &admin] {
        assert_eq!(s.bundle(token).await["skills"], json!([]));
    }
    let id = approved["skill_id"].as_str().unwrap();
    s.expect(
        Method::PUT,
        &format!("/v1/skills/{id}"),
        &owner,
        json!({"scope":"org"}),
        409,
    )
    .await;
    s.post(
        "/v1/skills",
        &admin,
        json!({"name":"release-check","scope":"group:ops","content":"changed"}),
        409,
    )
    .await;
    s.consent(&peer, "group:ops", false).await;
    assert_eq!(s.bundle(&peer_host).await["skills"], json!([]));
    assert_eq!(s.get("/v1/skills", &peer).await["skills"], json!([]));
    s.consent(&peer, "group:ops", true).await;
    s.sql(&format!(
        "DELETE FROM group_members WHERE user_id='{peer_id}'"
    ));
    assert_eq!(s.bundle(&peer_host).await["skills"], json!([]));
    assert_eq!(
        s.get(SUBSCRIPTIONS, &peer).await["subscriptions"],
        json!([])
    );
    s.audit();
}

#[tokio::test]
async fn personal_reviews_are_private_and_shared_reviews_have_separation_of_duties() {
    let s = Server::memory().await;
    let (_, member) = s.person("member", "ops", false);
    let (_, maintainer) = s.person("maintainer", "ops", true);
    let (_, admin) = s.account("admin", Role::OrgAdmin);
    let (owner_id, owner) = s.account("owner", Role::OrgOwner);
    let personal = s.post(PROPOSALS, &member, draft("personal"), 201).await;
    for reader in [&owner, &admin, &maintainer] {
        assert_eq!(s.get(PROPOSALS, reader).await["proposals"], json!([]));
        s.post(&review(&personal, "approve"), reader, json!({}), 403)
            .await;
    }
    s.post(&review(&personal, "approve"), &member, json!({}), 200)
        .await;
    assert_eq!(s.bundle(&member).await["skills"][0]["scope"], "personal");
    for reader in [&owner, &admin, &maintainer] {
        assert_eq!(s.bundle(reader).await["skills"], json!([]));
        assert_eq!(s.get("/v1/skills", reader).await["skills"], json!([]));
    }
    for author in [&member, &admin, &maintainer] {
        let item = s.post(PROPOSALS, author, draft("org"), 201).await;
        for actor in [author, &maintainer, &s.enrolled(&owner_id)] {
            s.post(&review(&item, "approve"), actor, json!({}), 403)
                .await;
        }
        s.post(&review(&item, "reject"), &owner, json!({}), 200)
            .await;
        s.post(&review(&item, "approve"), &owner, json!({}), 409)
            .await;
    }
    let team = s
        .post(PROPOSALS, &maintainer, draft("group:ops"), 201)
        .await;
    s.post(&review(&team, "approve"), &maintainer, json!({}), 403)
        .await;
    assert_eq!(s.count("SELECT count(*) FROM skills"), 1);
    let org = s.post(PROPOSALS, &member, draft("org"), 201).await;
    s.consent(&admin, "org", true).await;
    s.post(&review(&org, "approve"), &owner, json!({}), 200)
        .await;
    assert_eq!(s.bundle(&admin).await["skills"][0]["scope"], "org");
    s.post(&review(&team, "approve"), &owner, json!({}), 409)
        .await;
    s.audit();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn review_rolls_back_on_audit_failure_and_only_one_process_can_publish() {
    let disk = Disk::new();
    let a = disk.open().await;
    let (_, member) = a.person("member", "ops", false);
    let (_, admin) = a.person("maintainer", "ops", true);
    let (_, owner) = a.account("owner", Role::OrgOwner);
    let b = disk.open().await;
    let item = a.post(PROPOSALS, &member, draft("group:ops"), 201).await;
    let path = review(&item, "approve");
    let revision = a.state.current_policy_revision().unwrap();
    a.sql(
        "CREATE TRIGGER fail_review BEFORE INSERT ON audit_log WHEN NEW.action='skill.review'
           BEGIN SELECT RAISE(ABORT,'synthetic failure'); END;",
    );
    a.post(&path, &owner, json!({}), 500).await;
    assert_eq!(b.count("SELECT COUNT(*) FROM skills"), 0);
    assert_eq!(
        b.count("SELECT COUNT(*) FROM audit_log WHERE action='skill.publish'"),
        0
    );
    assert_eq!(b.state.current_policy_revision().unwrap(), revision);
    assert_eq!(
        b.get(PROPOSALS, &admin).await["proposals"][0]["status"],
        "pending"
    );
    a.sql("DROP TRIGGER fail_review");
    let (x, y) = tokio::join!(
        a.request(Method::POST, &path, &owner, json!({})),
        b.request(Method::POST, &path, &admin, json!({})),
    );
    let mut results = [x.0.as_u16(), y.0.as_u16()];
    results.sort();
    assert_eq!(results, [200, 409]);
    assert_eq!(a.state.current_policy_revision().unwrap(), revision + 1);
    assert_eq!(b.count("SELECT count(*) FROM skills"), 1);
    assert_eq!(
        a.count("SELECT count(*) FROM audit_log WHERE action='skill.publish'"),
        1
    );
    b.audit();
}

#[tokio::test]
async fn gates_apply_at_approval_and_departure_withdraws_pending_consent() {
    let s = Server::memory().await;
    let (uid, member) = s.person("member", "ops", false);
    let (_, admin) = s.person("admin", "ops", true);
    let pending = s.post(PROPOSALS, &member, draft("group:ops"), 201).await;
    let path = review(&pending, "approve");
    s.sql("UPDATE skill_proposals SET content='stolen@example.test'");
    s.post(&path, &admin, json!({}), 400).await;
    s.sql("UPDATE skill_proposals SET content='Something different.'");
    s.post(&path, &admin, json!({}), 409).await;
    s.sql(&format!("DELETE FROM group_members WHERE user_id='{uid}'"));
    assert_eq!(
        s.get(PROPOSALS, &admin).await["proposals"][0]["status"],
        "withdrawn"
    );
    s.post(&path, &admin, json!({}), 409).await;
    assert_eq!(s.count("SELECT count(*) FROM skills"), 0);
}

#[tokio::test]
async fn publication_invalidates_a_control_plan_and_an_old_write_cannot_replace_it() {
    let s = Server::memory().await;
    let (_, owner) = s.account("owner", Role::OrgOwner);
    let (_, member) = s.person("author", "ops", false);
    let before = s
        .client
        .get(format!("{}/v1/groups", s.base))
        .bearer_auth(&owner)
        .send()
        .await
        .unwrap()
        .headers()["etag"]
        .clone();
    let proposal = s.post(PROPOSALS, &member, draft("group:ops"), 201).await;
    s.post(&review(&proposal, "approve"), &owner, json!({}), 200)
        .await;
    s.post(&review(&proposal, "withdraw"), &member, json!({}), 409)
        .await;
    let old = s
        .client
        .post(format!("{}/v1/skills", s.base))
        .bearer_auth(&owner)
        .header("If-Match", before)
        .json(&json!({"scope":"group:ops","name":"release-check","content":"unreviewed"}))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 412);
    assert_eq!(
        s.get("/v1/skills", &owner).await["skills"][0]["sha256"],
        proposal["sha256"]
    );
}
