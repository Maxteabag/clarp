//! The provider and container platform are fixtures. Both HTTP hops, user
//! state, permission checks and accounting use the real server.
use super::*;

async fn body(request: RequestBuilder, expected: u16) -> Value {
    let result = request.send().await.unwrap();
    assert_eq!(result.status(), expected);
    result.json().await.unwrap()
}

#[tokio::test]
async fn invited_member_uses_one_metered_voice_exchange_before_offboarding() {
    let mut lab = Lab::new().await;
    let http = lab.state.http_client.clone();
    let origin = lab.org.clone();
    let post = |path: &str| http.post(format!("{origin}/v1/{path}"));
    let invite = body(
        post("invites").bearer_auth(&lab.owner).json(&json!({
            "email":"new@example.invalid", "display_name":"New", "role":"member", "groups":["team"]
        })),
        201,
    )
    .await;
    let join = body(
        post("auth/join").json(&json!({
            "code":invite["code"], "device_name":"fixture"
        })),
        200,
    )
    .await;
    let user = join["user"]["id"].as_str().unwrap();
    let access = join["access_token"].as_str().unwrap();
    let (make, provision) = lab
        .start(post("me/host").bearer_auth(access).json(&json!({})))
        .await;
    assert_eq!(make.path, "/provision");
    assert_eq!(
        make.headers[header::AUTHORIZATION],
        "Bearer fixture-hook-credential"
    );
    let creation: Value = serde_json::from_slice(&make.body).unwrap();
    assert_eq!(creation["user_id"], user);
    assert_eq!(creation["developer"], false);
    let host = creation["org_token"].as_str().unwrap();
    make.send(Json(
        json!({"host_url":lab.provider,"host_token":"dedicated-owner"}),
    ));
    let assigned = provision.await.unwrap().unwrap();
    assert_eq!(assigned.status(), 200);
    let assignment: Value = assigned.json().await.unwrap();
    assert_eq!(assignment["host_id"], creation["host_id"]);
    assert_eq!(assignment["session_token"], "dedicated-owner");

    let stt = || {
        post("audio/transcriptions")
            .bearer_auth(host)
            .header(header::CONTENT_TYPE, "audio/wav")
            .body(CLIP)
    };
    let (seen, job) = lab.start(stt()).await;
    seen.check(Service::Stt);
    assert_eq!(seen.body.as_ref(), CLIP);
    seen.send(transcription());
    let transcript = finish(job, 200).await.json::<Value>().await.unwrap();
    let ask = || {
        post("chat/completions").bearer_auth(host).json(&json!({
        "model":"europe","messages":[{"role":"user","content":transcript["text"]}],"stream":false
    }))
    };
    let (seen, job) = lab.start(ask()).await;
    seen.check(Service::Chat);
    let upstream: Value = serde_json::from_slice(&seen.body).unwrap();
    assert_eq!(upstream["model"], "private-europe");
    assert_eq!(upstream["messages"][0]["content"], "synthetic transcript");
    seen.send(Json(answer()));
    let response = finish(job, 200).await.json::<Value>().await.unwrap();
    let text = response["choices"][0]["message"]["content"]
        .as_str()
        .unwrap();
    assert_eq!(text, "synthetic output");
    let speak = || {
        post("audio/speech").bearer_auth(host).json(&json!({
            "model":"pilot-voice","input":text,"voice":"pilot","response_format":"mp3"
        }))
    };
    let (seen, job) = lab.start(speak()).await;
    seen.check(Service::Tts);
    assert_eq!(
        serde_json::from_slice::<Value>(&seen.body).unwrap()["input"],
        text
    );
    seen.send(audio(&text.chars().count().to_string()));
    assert_eq!(finish(job, 200).await.bytes().await.unwrap().as_ref(), MP3);
    let directory = || {
        http.get(format!("{origin}/v1/users"))
            .bearer_auth(&lab.owner)
    };
    let users = body(directory(), 200).await;
    let member = users["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["id"] == user)
        .unwrap();
    assert_eq!(member["active"], true);
    assert_eq!(member["managed_host_id"], creation["host_id"]);
    let rows = lab.rows(&lab.owner).await;
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for (service, input, output, cached, usd, nok) in [
        ("stt", 1500, 0, 0, 0.000150, 0.00150),
        ("llm", 10, 4, 2, 0.000033, 0.00033),
        ("tts", 16, 0, 0, 0.000240, 0.00240),
    ] {
        let row = rows.iter().find(|r| r["service"] == service).unwrap();
        assert_eq!(row["user_id"], user);
        assert_eq!(row["input_units"], input);
        assert_eq!(row["output_units"], output);
        assert_eq!(row["cached_units"], cached);
        assert_eq!(row["cost_usd"], usd);
        assert_eq!(row["cost_nok"], nok);
    }
    let (stop, job) = lab
        .start(
            post(&format!("users/{user}/offboard"))
                .bearer_auth(&lab.owner)
                .json(&json!({})),
        )
        .await;
    assert_eq!(stop.path, "/stop");
    assert_eq!(
        serde_json::from_slice::<Value>(&stop.body).unwrap()["host_id"],
        creation["host_id"]
    );
    stop.send(StatusCode::NO_CONTENT);
    assert_eq!(job.await.unwrap().unwrap().status(), 200);
    lab.denied(stt(), 401).await;
    lab.denied(ask(), 401).await;
    lab.denied(speak(), 401).await;
    lab.denied(post("me/host").bearer_auth(access), 401).await;
    assert_eq!(lab.count(), 3);
}
