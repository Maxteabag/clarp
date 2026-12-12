use super::*;

#[test]
fn production_origins_and_private_pins_are_explicit_and_mutually_exclusive_with_mocks() {
    let production = |url: &str| {
        json!({"stt":{
            "base_url":url,"token_file":"/private/key","usd":100,"nok":1100
        }})
    };
    let valid = |v: &Value| Config::parse(&v.to_string()).is_some();
    for origin in [
        "http://127.0.0.1:9000",
        "https://localhost:9000",
        "http://voice.example.invalid",
        "https://user:password@voice.example.invalid",
        "https://voice.example.invalid/v1",
        "https://voice.example.invalid/path/..",
        "https://voice.example.invalid?key=test",
        "https://voice.example.invalid#query",
        "https://127.0.0.1",
        "https://[::1]",
        "https://169.254.169.254",
        "https://10.0.0.1",
        "https://100.100.0.204",
        "https://voice.example.invalid:0",
    ] {
        assert!(!valid(&production(origin)), "{origin}");
    }
    let mut settings = production("https://voice.example.invalid");
    assert!(valid(&settings));
    for addr in ["10.2.3.4", "100.100.0.204"] {
        settings["stt"]["private_ip"] = json!(addr);
        assert!(valid(&settings), "{addr}");
    }
    for addr in ["127.0.0.1", "192.0.2.1", "169.254.169.254", "::1"] {
        settings["stt"]["private_ip"] = json!(addr);
        assert!(!valid(&settings));
    }
    let mut mock = production("http://127.0.0.1:8080/");
    mock["mock_loopback"] = json!(true);
    assert!(valid(&mock));
    for url in [
        "http://localhost",
        "http://10.0.0.1",
        "https://voice.example.invalid",
        "http://[::ffff:127.0.0.1]",
    ] {
        mock["stt"]["base_url"] = json!(url);
        assert!(!valid(&mock));
    }
}

#[test]
fn wrong_rate_schemas_ambiguous_profiles_and_unpinned_local_routes_stay_off() {
    let valid = |v: &Value| Config::parse(&v.to_string()).is_some();
    let original = settings("http://127.0.0.1:7777", "/private/key");
    assert!(valid(&original));
    for (path, value) in [
        ("/tts/nok", json!(0)),
        ("/stt/usd", json!(-1)),
        ("/stt/nok", json!(0.1)),
        ("/llm/0/usd/input", json!("1")),
        ("/llm/0/nok/cached", Value::Null),
        ("/llm/0/usd", json!(100)),
        ("/llm/1/profile", json!("europe")),
        ("/stt/token_file", json!("relative-key")),
        ("/tts/model", json!(" ")),
    ] {
        let mut config = original.clone();
        *config.pointer_mut(path).unwrap() = value;
        assert!(!valid(&config), "{path}");
    }
    let mut local = json!({"llm":[original["llm"][1]]});
    local["llm"][0]["base_url"] = json!("https://local.example.invalid");
    assert!(!valid(&local));
    local["llm"][0]["private_ip"] = json!("192.168.12.34");
    assert!(valid(&local));
    local["llm"][0]["base_url"] = json!("https://93.184.216.34");
    assert!(!valid(&local));
}

#[tokio::test]
async fn token_rotation_permission_errors_and_redirects_never_expose_credentials() {
    let mut lab = Lab::new().await;
    let rotated = "rotated-synthetic-credential";
    std::fs::write(&lab.file, rotated).unwrap();
    let (seen, job) = lab.start(lab.stt()).await;
    assert_eq!(
        seen.headers[header::AUTHORIZATION],
        format!("Bearer {rotated}")
    );
    let redirect = Response::builder()
        .status(307)
        .header(header::LOCATION, format!("{}/alternate", lab.provider))
        .header(header::SET_COOKIE, rotated)
        .body(Body::from(format!("{rotated} {PROMPT}")))
        .unwrap();
    seen.send(redirect);
    tokio::select! {
        _ = lab.observed.recv() => panic!("redirect followed"),
        result = finish(job,502) => {
            let message = result.text().await.unwrap();
            assert!(!message.contains(rotated));
            assert!(!message.contains(PROMPT));
            assert!(!message.contains(&lab.provider));
        }
    }
    std::fs::write(&lab.file, "invalid\nsecond-line").unwrap();
    lab.denied(lab.stt(), 503).await;
    std::fs::write(&lab.file, &lab.alice).unwrap();
    lab.denied(lab.stt(), 503).await;
    std::fs::write(&lab.file, &lab.bob).unwrap();
    lab.denied(lab.stt(), 503).await;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&lab.file, rotated).unwrap();
        std::fs::set_permissions(&lab.file, std::fs::Permissions::from_mode(0o644)).unwrap();
        lab.denied(lab.stt(), 503).await;
    }
    std::fs::remove_file(&lab.file).unwrap();
    lab.denied(lab.stt(), 503).await;
    assert_eq!(lab.count(), 0);
}

#[tokio::test]
async fn missing_ambiguous_or_out_of_range_usage_is_never_estimated() {
    let mut lab = Lab::new().await;
    for report in [
        json!({"text":"test"}),
        json!({"text":"test","duration":1.5}),
        json!({"text":"test","usage":{"duration_ms":1.5}}),
        json!({"text":"test","usage":{"duration_ms":-1}}),
        json!({"text":"test","usage":{"duration_ms":"15"}}),
    ] {
        let (seen, job) = lab.start(lab.stt()).await;
        seen.send(Json(report));
        finish(job, 502).await;
    }
    let mut duplicate = audio("4");
    duplicate
        .headers_mut()
        .append("x-pod-billable-characters", "5".parse().unwrap());
    for response in [
        duplicate,
        audio("1.2"),
        audio("-1"),
        audio("4,4"),
        audio("9223372036854775807"),
        ([(header::CONTENT_TYPE, "audio/mpeg")], MP3).into_response(),
        Json(json!({"error":SECRET})).into_response(),
    ] {
        let (seen, job) = lab.start(lab.tts()).await;
        seen.send(response);
        finish(job, 502).await;
    }
    for invalid in [
        Value::Null,
        json!({"prompt_tokens":10,"completion_tokens":4}),
        json!({"prompt_tokens":1,"completion_tokens":4,"prompt_tokens_details":{"cached_tokens":2}}),
        json!({"prompt_tokens":1,"completion_tokens":-1,"prompt_tokens_details":{"cached_tokens":0}}),
        json!({"prompt_tokens":1,"completion_tokens":4,"prompt_tokens_details":{"cached_tokens":1.1}}),
    ] {
        let (seen, job) = lab.start(lab.chat("europe", false)).await;
        let mut reply = answer();
        reply["usage"] = invalid;
        seen.send(Json(reply));
        finish(job, 502).await;
    }
    assert_eq!(lab.count(), 0);
}

#[tokio::test]
async fn provider_errors_and_echoed_secrets_do_not_escape_in_data_or_headers() {
    let mut lab = Lab::new().await;
    let (seen, job) = lab.start(lab.chat("europe", false)).await;
    seen.send(
        Response::builder()
            .status(401)
            .header(header::SET_COOKIE, SECRET)
            .body(Body::from(format!("{SECRET} {PROMPT}")))
            .unwrap(),
    );
    let error = finish(job, 502).await.text().await.unwrap();
    assert!(!error.contains(SECRET));
    assert!(!error.contains(PROMPT));

    let (seen, job) = lab.start(lab.stt()).await;
    seen.send(Json(json!({"text":SECRET,"usage":{"duration_ms":1500}})));
    assert!(!finish(job, 502)
        .await
        .text()
        .await
        .unwrap()
        .contains(SECRET));
    let (seen, job) = lab.start(lab.chat("europe", false)).await;
    let mut reply = answer();
    reply["choices"][0]["message"]["content"] = json!(SECRET);
    seen.send(Json(reply));
    assert!(!finish(job, 502)
        .await
        .text()
        .await
        .unwrap()
        .contains(SECRET));
    let (seen, job) = lab.start(lab.tts()).await;
    let mut mp3 = audio("8");
    *mp3.body_mut() = Body::from([MP3, SECRET.as_bytes()].concat());
    seen.send(mp3);
    assert!(!finish(job, 502)
        .await
        .text()
        .await
        .unwrap()
        .contains(SECRET));
    // Three valid usage reports, still owed despite withheld content.
    assert_eq!(lab.count(), 3);
}

#[tokio::test]
async fn binary_audio_checks_both_credentials_at_any_offset_before_delivery() {
    let mut lab = Lab::new().await;
    for secret in [SECRET.to_owned(), lab.alice.clone()] {
        for offset in [0, 8191, 65536] {
            let (seen, job) = lab.start(lab.tts()).await;
            let mut mp3 = audio("8");
            let mut bytes = vec![0xff; offset];
            bytes.extend_from_slice(secret.as_bytes());
            bytes.push(0);
            *mp3.body_mut() = Body::from(bytes);
            seen.send(mp3);
            let error = finish(job, 502).await.bytes().await.unwrap();
            assert!(!error.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }
    }
    assert_eq!(lab.count(), 6);
}
