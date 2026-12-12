//! One real paired Host through the same WebSocket router and SQL ledger.
//! Only the Vertex edge is substituted. The production binary has no URL switch.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::process::{Command, Stdio};

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "requires the matching Rust Host and shim in a sealed loopback-only Linux container"]
async fn signed_host_oracle_round_trip() {
    let lab = Lab::new(60).await;
    let origin = lab
        .url
        .replace("ws://", "http://")
        .replace("/v1/live/gemini/ws", "");
    let http = &lab.state.http_client;
    http.put(format!("{origin}/v1/routing/org"))
        .bearer_auth(&lab.owner)
        .json(
            &json!({"managed_mode":true, "allow_raw_models":false,"gateway_url":origin,
            "profiles":[{"id":"europe","label":"Europe","default":true}]}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    http.post(format!("{origin}/v1/managed-hosts"))
        .bearer_auth(&lab.owner)
        .json(&json!({"id":"personal","user_id":lab.member,
            "host_name":"Dedicated","host_url":"https://fixture.example.invalid",
            "host_token":"synthetic-owner-alias"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let grant: Value = http
        .post(format!("{origin}/v1/me/host/credential"))
        .bearer_auth(&lab.token)
        .json(&json!({"host_id":"personal"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let settings = json!({"org":origin,"token":grant["org_token"],
        "public_key":lab.state.signing_key.public_key_b64()});
    let driver = tokio::task::spawn_blocking(move || {
        let mut process = Command::new("/usr/bin/python3")
            .arg("-B")
            .arg("/opt/pod-tests/managed_oracle_pair.py")
            .arg("/opt/bin/clarp-host")
            .env_clear()
            .env("HOME", "/tmp")
            .env("PATH", "/usr/bin:/bin")
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        process
            .stdin
            .take()
            .unwrap()
            .write_all(settings.to_string().as_bytes())
            .unwrap();
        process.wait().unwrap()
    });
    let (socket, _) = timeout(Duration::from_secs(40), lab.mock.accept())
        .await
        .unwrap()
        .unwrap();
    let mut vertex = accept_hdr_async(socket, |request: &Upgrade, response| {
        assert_eq!(
            request.uri().path(),
            "/ws/google.cloud.aiplatform.v1.LlmBidiService/BidiGenerateContent"
        );
        assert_eq!(request.headers()["authorization"], "Bearer synthetic");
        Ok(response)
    })
    .await
    .unwrap();
    let setup = receive(&mut vertex).await;
    assert!(setup["setup"]["model"]
        .as_str()
        .unwrap()
        .contains("/locations/europe-west4/"));
    assert_eq!(
        setup["setup"]["contextWindowCompression"]["slidingWindow"]["targetTokens"],
        "8192"
    );
    assert_eq!(
        setup["setup"]["tools"][0]["functionDeclarations"][0]["name"],
        "delegate_to_agent"
    );
    assert!(!setup
        .to_string()
        .contains(grant["org_token"].as_str().unwrap()));
    vertex
        .send(Message::text(r#"{"setupComplete":{}}"#))
        .await
        .unwrap();
    let audio = receive(&mut vertex).await;
    let input = &audio["realtimeInput"]["audio"];
    assert_eq!(input["mimeType"], "audio/pcm;rate=16000");
    let pcm = STANDARD.decode(input["data"].as_str().unwrap()).unwrap();
    assert_eq!(pcm.len(), 3840);
    assert!(pcm.iter().any(|b| *b != 0));
    let mut frame = snapshot();
    frame["serverContent"] = json!({
        "modelTurn":{"parts":[{"inlineData":{"mimeType":"audio/pcm;rate=24000",
            "data":STANDARD.encode([0_u8,16,0,240].repeat(1440))}}]},
        "inputTranscription":{"text":"hello"}, "outputTranscription":{"text":"hi"},
        "turnComplete":true
    });
    vertex.send(Message::text(frame.to_string())).await.unwrap();
    closed(&mut vertex).await;
    assert!(driver.await.unwrap().success());
    let usage = lab
        .usage(Request::get("/v1/usage/summary?window=30d"), Value::Null)
        .await;
    let rows = usage["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["service"], "live_voice");
    assert_eq!(row["user_id"], lab.member);
    assert_eq!(row["input_units"], 9);
    assert_eq!(row["cached_units"], 2);
    assert_eq!(row["output_units"], 2);
    assert_eq!(row["cost_usd"].as_f64(), Some(20.0));
    assert_eq!(row["cost_nok"].as_f64(), Some(40.0));
    lab.cap(20).await;
    assert!(lab.rejected(lab.request()).await.is_client_error());
    lab.no_dial().await;
}
