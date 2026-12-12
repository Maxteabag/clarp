use super::*;
use org_core::sha256_hex;
use tower::ServiceExt;

#[tokio::test]
async fn group_membership_and_current_profile_decide_model_and_effort() {
    let mut lab = Lab::new().await;
    for name in ["private-europe", "project", "europe ", "unsafe"] {
        lab.denied(lab.chat(name, false), 403).await;
    }
    lab.put(
        "/v1/groups/team/routing",
        json!({
            "profiles":[{"id":"project","label":"Research","upstream_model":"private-project"}]
        }),
    )
    .await;
    let request = lab
        .post(Service::Chat, &lab.bob)
        .json(&chat("project", false));
    lab.denied(request, 403).await;
    let mut effort = chat("project", false);
    effort["reasoning_effort"] = json!("high");
    lab.denied(lab.post(Service::Chat, &lab.alice).json(&effort), 403)
        .await;
    let (seen, result) = lab.start(lab.chat("project", false)).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&seen.body).unwrap()["model"],
        "private-project"
    );
    seen.send(Json(answer()));
    let received: Value = finish(result, 200).await.json().await.unwrap();
    assert_eq!(received["model"], "project");
    lab.put(
        "/v1/groups/team/routing",
        json!({
            "profiles":[{"id":"project","label":"Research","upstream_model":"different"}]
        }),
    )
    .await;
    lab.denied(lab.chat("project", false), 403).await;
    assert_eq!(lab.count(), 1);
}

#[tokio::test]
async fn organization_and_group_local_restrictions_block_cloud_speech_and_chat() {
    let mut lab = Lab::new().await;
    lab.put("/v1/policies/org", json!({"require_local_stt":true}))
        .await;
    lab.denied(lab.stt(), 403).await;
    lab.denied(lab.tts(), 403).await;
    let (seen, job) = lab.start(lab.chat("europe", false)).await;
    seen.send(Json(answer()));
    finish(job, 200).await;

    lab.put("/v1/policies/org", json!({})).await;
    lab.put("/v1/groups/team/policy", json!({"require_local_stt":true}))
        .await;
    lab.denied(lab.stt(), 403).await;
    lab.denied(lab.tts(), 403).await;
    let (seen, job) = lab
        .start(lab.post(Service::Tts, &lab.bob).json(&speech()))
        .await;
    seen.send(audio("4"));
    finish(job, 200).await;

    lab.put(
        "/v1/groups/team/policy",
        json!({"data_classification":"confidential_local"}),
    )
    .await;
    for request in [
        lab.stt(),
        lab.tts(),
        lab.chat("europe", true),
        lab.chat("unsafe", false),
    ] {
        lab.denied(request, 403).await;
    }
    let (seen, job) = lab.start(lab.chat("local", false)).await;
    assert_eq!(
        serde_json::from_slice::<Value>(&seen.body).unwrap()["model"],
        "private-local"
    );
    seen.send(Json(answer()));
    finish(job, 200).await;
    lab.put(
        "/v1/policies/org",
        json!({"data_classification":"confidential_local"}),
    )
    .await;
    lab.denied(
        lab.post(Service::Chat, &lab.bob)
            .json(&chat("europe", false)),
        403,
    )
    .await;
    assert_eq!(lab.count(), 3);
}

#[tokio::test]
async fn midflight_disable_withholds_result_and_preserves_the_incurred_charge() {
    let mut lab = Lab::new().await;
    let host = lab.enroll().await;
    let (seen, job) = lab
        .start(lab.post(Service::Tts, &host).json(&speech()))
        .await;
    lab.state
        .db
        .write(|conn| {
            conn.execute("UPDATE users SET active=0 WHERE id=?1", [&lab.a])?;
            Ok(())
        })
        .unwrap();
    seen.send(audio("17"));
    let denied = finish(job, 401).await.bytes().await.unwrap();
    assert_ne!(denied.as_ref(), MP3);
    lab.denied(lab.post(Service::Tts, &host).json(&speech()), 401)
        .await;
    lab.denied(lab.chat("europe", false), 401).await;
    assert_eq!(lab.rows(&lab.owner).await[0]["user_id"], lab.a);
    assert_eq!(lab.rows(&lab.owner).await[0]["input_units"], 17);
    assert_eq!(lab.count(), 1);
}

#[tokio::test]
async fn host_revocation_and_device_ownership_are_checked_at_admission() {
    let mut lab = Lab::new().await;
    let host = lab.enroll().await;
    lab.state
        .db
        .write(|conn| {
            conn.execute(
                "UPDATE tokens SET revoked=1 WHERE token_hash=?1",
                [sha256_hex(host.as_bytes())],
            )?;
            conn.execute(
                "UPDATE devices SET user_id=?1 WHERE user_id=?2",
                [&lab.b, &lab.a],
            )?;
            Ok(())
        })
        .unwrap();
    lab.denied(lab.post(Service::Tts, &host).json(&speech()), 401)
        .await;
    lab.denied(lab.tts(), 403).await;
    lab.denied(
        lab.post(Service::Chat, &lab.bob)
            .json(&chat("europe", true))
            .header(header::ORIGIN, "null"),
        403,
    )
    .await;
    lab.denied(
        lab.post(Service::Tts, &lab.bob)
            .query(&[("key", "ignored")])
            .json(&speech()),
        403,
    )
    .await;
    assert_eq!(lab.count(), 0);
}

#[tokio::test]
async fn the_member_is_reauthenticated_after_upload_before_any_provider_call() {
    let mut lab = Lab::new().await;
    let raw = settings(&lab.provider, lab.file.to_str().unwrap()).to_string();
    let app = routes(Some(Config::parse(&raw).unwrap())).with_state(lab.state.clone());
    let db = lab.state.db.clone();
    let user = lab.a.clone();
    // Body polling starts only once the first auth snapshot has succeeded.
    let body = Body::from_stream(futures_util::stream::once(async move {
        db.write(|conn| {
            conn.execute("UPDATE users SET active=0 WHERE id=?1", [user])?;
            Ok(())
        })
        .unwrap();
        Ok::<_, std::io::Error>(Bytes::from_static(CLIP))
    }));
    let req = http::Request::post(Service::Stt.path())
        .header(header::AUTHORIZATION, format!("Bearer {}", lab.alice))
        .header(header::CONTENT_TYPE, "audio/mpeg")
        .body(body)
        .unwrap();
    tokio::select! {
        response = app.oneshot(req) => assert_eq!(response.unwrap().status(),401),
        _ = lab.observed.recv() => panic!("request dispatched after deactivation"),
    }
    assert_eq!(lab.count(), 0);
}

#[tokio::test]
async fn caller_costs_extra_endpoints_and_unsupported_media_cannot_reach_the_adapter() {
    let mut lab = Lab::new().await;
    for (field, value) in [
        ("cost_usd", json!(0)),
        ("cost_nok", json!(0)),
        ("usage", usage()),
        ("user_id", json!(lab.b)),
        ("base_url", json!(lab.provider)),
        ("provider", json!("other")),
        ("reasoning_effort", json!("unknown")),
        ("tools", json!([{"type":"hosted"}])),
    ] {
        let mut body = chat("europe", true);
        body[field] = value;
        lab.denied(lab.post(Service::Chat, &lab.alice).json(&body), 400)
            .await;
    }
    let mut body = speech();
    body["event_id"] = json!("forged");
    lab.denied(lab.post(Service::Tts, &lab.alice).json(&body), 400)
        .await;
    body = speech();
    body["response_format"] = json!("wav");
    lab.denied(lab.post(Service::Tts, &lab.alice).json(&body), 400)
        .await;
    lab.denied(lab.post(Service::Stt, &lab.alice).json(&body), 415)
        .await;
    lab.denied(lab.stt().header(header::CONTENT_ENCODING, "gzip"), 415)
        .await;
    lab.denied(lab.stt().header(header::CONTENT_TYPE, "audio/wav"), 415)
        .await;
    lab.denied(
        lab.post(Service::Tts, &lab.alice)
            .header(header::CONTENT_TYPE, "application/json")
            .body(PROMPT),
        400,
    )
    .await;
    assert_eq!(lab.count(), 0);
}

#[tokio::test]
async fn absent_or_omitted_adapters_stay_closed_before_body_processing() {
    let lab = Lab::new().await;
    for raw in [None, Some("{}"), Some("invalid")] {
        let app = routes(raw.and_then(Config::parse)).with_state(lab.state.clone());
        for service in [Service::Chat, Service::Stt, Service::Tts] {
            let request = http::Request::post(service.path())
                .header(header::AUTHORIZATION, format!("Bearer {}", lab.alice))
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), 503);
        }
    }
    assert_eq!(lab.count(), 0);
}

#[tokio::test]
async fn warm_authorization_reads_current_host_and_group_state_for_each_caller() {
    let mut lab = Lab::new().await;
    let host = lab.enroll().await;
    let (seen, first) = lab
        .start(lab.post(Service::Tts, &host).json(&speech()))
        .await;
    seen.send(audio("5"));
    finish(first, 200).await;

    lab.state
        .db
        .write(|conn| {
            conn.execute(
                "UPDATE tokens SET revoked=1 WHERE token_hash=?1",
                [sha256_hex(host.as_bytes())],
            )?;
            Ok(())
        })
        .unwrap();
    lab.denied(lab.post(Service::Tts, &host).json(&speech()), 401)
        .await;
    lab.put("/v1/groups/team/policy", json!({"require_local_stt":true}))
        .await;
    lab.denied(lab.tts(), 403).await;
    let (seen, other) = lab
        .start(lab.post(Service::Tts, &lab.bob).json(&speech()))
        .await;
    seen.send(audio("8"));
    finish(other, 200).await;

    lab.put("/v1/groups/team/policy", json!({"require_local_stt":false}))
        .await;
    let (seen, restored) = lab.start(lab.tts()).await;
    seen.send(audio("12"));
    finish(restored, 200).await;
    assert_eq!(lab.rows(&lab.alice).await[0]["input_units"], 17);
    assert_eq!(lab.rows(&lab.bob).await[0]["input_units"], 8);
    assert_eq!(lab.count(), 3);
}
