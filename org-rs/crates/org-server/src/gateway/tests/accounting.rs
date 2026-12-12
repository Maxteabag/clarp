use super::*;

#[tokio::test]
async fn speech_binds_the_enrolled_host_and_device_to_separate_real_ledgers() {
    let mut lab = Lab::new().await;
    let host = lab.enroll().await;
    let stt = lab
        .post(Service::Stt, &host)
        .header(header::CONTENT_TYPE, "audio/x-m4a")
        .header("x-pod-user", &lab.b)
        .header("x-pod-session", "client-session")
        .header("x-forwarded-user", &lab.b)
        .header("x-forwarded-host", "untrusted.example.invalid")
        .header("x-api-key", "must-not-leave")
        .header("cookie", "caller-cookie")
        .header("idempotency-key", "forged-event")
        .body(CLIP);
    let (seen, result) = lab.start(stt).await;
    seen.check(Service::Stt);
    assert_eq!(seen.headers[header::CONTENT_TYPE], "audio/x-m4a");
    assert_eq!(seen.body.as_ref(), CLIP);
    seen.send(transcription());
    let body = finish(result, 200).await.json::<Value>().await.unwrap();
    assert_eq!(body, json!({"text":"synthetic transcript"}));

    let tts = lab
        .post(Service::Tts, &lab.bob)
        .json(&speech())
        .header("x-pod-user", &lab.a)
        .header("x-pod-billable-characters", "999999")
        .header("idempotency-key", "forged-event");
    let (seen, result) = lab.start(tts).await;
    seen.check(Service::Tts);
    assert_eq!(seen.headers[header::ACCEPT], "audio/mpeg");
    let mut expected = speech();
    expected["model"] = json!("private-tts");
    assert_eq!(
        serde_json::from_slice::<Value>(&seen.body).unwrap(),
        expected
    );
    seen.send(audio("7"));
    let response = finish(result, 200).await;
    assert_eq!(response.headers()[header::CONTENT_TYPE], "audio/mpeg");
    assert!(!response.headers().contains_key("x-pod-billable-characters"));
    assert_eq!(response.bytes().await.unwrap().as_ref(), MP3);

    let a = json!([{"user_id":lab.a,"group_slug":null,"service":"stt","input_units":1500,
        "output_units":0,"cached_units":0,"cost_usd":0.00015,"cost_nok":0.0015}]);
    let b = json!([{"user_id":lab.b,"group_slug":null,"service":"tts","input_units":7,
        "output_units":0,"cached_units":0,"cost_usd":0.000105,"cost_nok":0.00105}]);
    assert_eq!(lab.rows(&host).await, a);
    assert_eq!(lab.rows(&lab.alice).await, a);
    assert_eq!(lab.rows(&lab.bob).await, b);
    let all = lab.rows(&lab.owner).await;
    assert_eq!(all.as_array().unwrap().len(), 2);
    assert_eq!(lab.count(), 2);
    lab.state.db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT actor_user_id,resource,metadata_json FROM audit_log WHERE action='usage.event' ORDER BY seq"
        )?;
        let mut rows = stmt.query([])?;
        for id in [&lab.a,&lab.b] {
            let row = rows.next()?.unwrap();
            assert_eq!(row.get::<_,String>(0)?,*id);
            let event = row.get::<_,String>(1)?;
            assert!(event.starts_with("http-"));
            let metadata = row.get::<_,String>(2)?;
            assert_eq!(serde_json::from_str::<Value>(&metadata).unwrap()["source"], "http_gateway");
            for secret in [PROMPT,SECRET,"synthetic transcript","synthetic-wave","client-session",
                "forged-event",&lab.alice,&host,&lab.bob] {
                assert!(!metadata.contains(secret));
                assert!(!event.contains(secret));
            }
        }
        assert!(rows.next()?.is_none());
        Ok(())
    }).unwrap();
}

#[tokio::test]
async fn json_completion_uses_selected_profile_function_calls_and_final_cache_totals() {
    let mut lab = Lab::new().await;
    let mut input = chat("europe", true);
    input["stream_options"] = json!({"include_usage":false});
    input["reasoning_effort"] = json!("medium");
    input["tools"] = json!([{"type":"function","function":{"name":"lookup"}}]);
    let request = lab
        .post(Service::Chat, &lab.alice)
        .header("x-pod-profile", "local")
        .header("x-pod-user", &lab.b)
        .json(&input);
    let (seen, result) = lab.start(request).await;
    seen.check(Service::Chat);
    let received: Value = serde_json::from_slice(&seen.body).unwrap();
    input["model"] = json!("private-europe");
    input["stream_options"]["include_usage"] = json!(true);
    assert_eq!(received, input);
    let mut upstream = answer();
    upstream["extra_debug"] = json!(SECRET);
    upstream["usage"]["cost_usd"] = json!(123456);
    upstream["choices"][0]["message"]["tool_calls"] = json!([{
        "id":"tool_1","type":"function","function":{"name":"lookup","arguments":"{}"}
    }]);
    seen.send(Json(upstream.clone()));
    let received = finish(result, 200).await.json::<Value>().await.unwrap();
    assert_eq!(received["choices"], upstream["choices"]);
    assert_eq!(received["model"], "europe");
    assert_eq!(received["usage"], usage());
    assert!(!received.to_string().contains(SECRET));
    assert_eq!(
        lab.rows(&lab.alice).await,
        json!([{
            "user_id":lab.a, "group_slug":null, "service":"llm","input_units":10,"output_units":4,
            "cached_units":2,"cost_usd":0.000033,"cost_nok":0.00033
        }])
    );
    assert_eq!(lab.rows(&lab.bob).await, json!([]));
    assert_eq!(lab.count(), 1);
}

#[tokio::test]
async fn concurrent_burst_cannot_share_the_last_hard_group_balance() {
    let mut lab = Lab::new().await;
    lab.put(
        "/v1/usage/budgets",
        json!({
            "group_slug":"team","monthly_usd":0.00015,"enforcement":"hard"
        }),
    )
    .await;
    let (first, stt) = lab.start(lab.stt()).await;
    // Hold the authoritative bill back until every competing request finishes.
    let mut burst = tokio::task::JoinSet::new();
    for _ in 0..8 {
        for request in [lab.stt(), lab.tts(), lab.chat("europe", false)] {
            burst.spawn(request.send());
        }
    }
    timeout(WAIT, async {
        while !burst.is_empty() {
            tokio::select! {
                _ = lab.observed.recv() => panic!("second provider dispatch"),
                result = burst.join_next() => {
                    let response = result.unwrap().unwrap().unwrap();
                    assert_eq!(response.status(), 429);
                    assert_eq!(response.json::<Value>().await.unwrap()["error"], "budget_exceeded");
                }
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(lab.count(), 0);
    first.send(transcription());
    finish(stt, 200).await;
    assert_eq!(lab.count(), 1);
    let response = lab
        .state
        .http_client
        .get(format!("{}/v1/usage/budgets", lab.org))
        .bearer_auth(&lab.owner)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(response["budgets"][0]["spent_usd"], 0.00015);
    assert_eq!(response["budgets"][0]["exceeded"], true);
    for request in [lab.stt(), lab.tts(), lab.chat("local", true)] {
        lab.denied(request, 429).await;
    }
    let (seen, result) = lab
        .start(lab.post(Service::Tts, &lab.bob).json(&speech()))
        .await;
    seen.send(audio("1"));
    finish(result, 200).await;
    assert_eq!(lab.count(), 2);
}

#[tokio::test]
async fn soft_cap_allows_the_call_hard_user_cap_blocks_it_before_dial() {
    let mut lab = Lab::new().await;
    lab.put(
        "/v1/usage/budgets",
        json!({
            "user_id":lab.a,"monthly_usd":0,"enforcement":"soft"
        }),
    )
    .await;
    let (seen, job) = lab.start(lab.chat("europe", false)).await;
    seen.send(Json(answer()));
    finish(job, 200).await;
    lab.put(
        "/v1/usage/budgets",
        json!({
            "user_id":lab.a,"monthly_usd":0.000033,"enforcement":"hard"
        }),
    )
    .await;
    lab.denied(lab.chat("europe", false), 429).await;
    lab.denied(lab.stt(), 429).await;
    assert_eq!(lab.count(), 1);
}

#[tokio::test]
async fn a_ledger_error_never_releases_a_successful_unbilled_response() {
    let mut lab = Lab::new().await;
    let (seen, job) = lab.start(lab.stt()).await;
    lab.state
        .db
        .write(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER reject_bill BEFORE INSERT ON usage_ledger
            BEGIN SELECT RAISE(ABORT,'private database failure'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    seen.send(transcription());
    let text = finish(job, 503).await.text().await.unwrap();
    assert!(!text.contains("private database failure"));
    assert!(!text.contains("synthetic transcript"));
    assert_eq!(lab.count(), 0);
}

#[tokio::test]
async fn closing_the_client_before_response_headers_does_not_cancel_settlement() {
    let mut lab = Lab::new().await;
    let (seen, job) = lab.start(lab.stt()).await;
    job.abort();
    assert!(job.await.unwrap_err().is_cancelled());
    seen.send(transcription());
    lab.wait_for_charge().await;
    assert_eq!(lab.rows(&lab.alice).await[0]["input_units"], 1500);
}

#[tokio::test]
async fn failed_provider_and_partial_charge_release_the_user_balance() {
    let mut lab = Lab::new().await;
    lab.put(
        "/v1/usage/budgets",
        json!({
            "user_id":lab.a,"monthly_usd":0.000066,"enforcement":"hard"
        }),
    )
    .await;
    let (seen, failed) = lab.start(lab.stt()).await;
    lab.denied(lab.tts(), 429).await;
    seen.send(StatusCode::SERVICE_UNAVAILABLE);
    finish(failed, 502).await;
    assert_eq!(lab.count(), 0);
    for _ in 0..2 {
        let (seen, job) = lab.start(lab.chat("europe", false)).await;
        seen.send(Json(answer()));
        finish(job, 200).await;
    }
    lab.denied(lab.stt(), 429).await;
    assert_eq!(lab.count(), 2);
}
