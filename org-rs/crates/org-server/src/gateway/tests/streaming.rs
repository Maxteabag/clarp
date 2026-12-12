use super::*;
use futures_util::stream::unfold;
use std::convert::Infallible;

struct Feed(mpsc::Sender<Bytes>);

impl Feed {
    fn connect(observed: Observed) -> Self {
        let (tx, rx) = mpsc::channel::<Bytes>(4);
        let body = Body::from_stream(unfold(rx, |mut rx| async move {
            let chunk = rx.recv().await?;
            Some((Ok::<_, Infallible>(chunk), rx))
        }));
        observed.send(
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
                .header(header::SET_COOKIE, SECRET)
                .body(body)
                .unwrap(),
        );
        Self(tx)
    }

    async fn bytes(&self, chunk: &[u8]) {
        timeout(WAIT, self.0.send(Bytes::copy_from_slice(chunk)))
            .await
            .unwrap()
            .unwrap();
        tokio::task::yield_now().await;
    }

    async fn data(&self, data: &Value) {
        self.bytes(format!("data: {data}\n\n").as_bytes()).await
    }

    async fn done(&self) {
        self.bytes(b"data: [DONE]\n\n").await;
    }
}

async fn first_event(response: &mut reqwest::Response) -> String {
    timeout(WAIT, async {
        let mut data = Vec::new();
        while !data.ends_with(b"\n\n") {
            data.extend_from_slice(&response.chunk().await.unwrap().unwrap());
        }
        String::from_utf8(data).unwrap()
    })
    .await
    .expect("first delta blocked behind the final usage report")
}

async fn begin(lab: &mut Lab) -> (Feed, reqwest::Response) {
    let (observed, job) = lab.start(lab.chat("europe", true)).await;
    observed.check(Service::Chat);
    assert_eq!(observed.headers[header::ACCEPT], "text/event-stream");
    let request: Value = serde_json::from_slice(&observed.body).unwrap();
    assert_eq!(request["stream_options"]["include_usage"], true);
    let feed = Feed::connect(observed);
    let frame = ": ping\r\ndata: {\"model\":\"private-europe\",\r\ndata: \"choices\":[{\"delta\":{\"content\":\"ø\"}}],\"usage\":null}\r\n\r\n";
    for byte in frame.as_bytes() {
        feed.bytes(&[*byte]).await;
    }
    let mut response = finish(job, 200).await;
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let received = first_event(&mut response).await;
    assert!(!received.contains("private-europe"));
    let payload: Value =
        serde_json::from_str(received.trim().strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(payload["choices"][0]["delta"]["content"], "ø");
    assert_eq!(payload["model"], "europe");
    assert_eq!(lab.count(), 0);
    (feed, response)
}

fn report() -> Value {
    json!({"usage":usage(),"choices":[]})
}

async fn expect_incomplete(response: reqwest::Response) {
    let result = timeout(WAIT, response.bytes()).await.unwrap();
    assert!(
        result.is_err(),
        "an incomplete response must not be a clean EOF"
    );
}

#[tokio::test]
async fn streams_immediately_preserves_tools_and_meters_split_and_replayed_usage_once() {
    let mut lab = Lab::new().await;
    lab.put(
        "/v1/usage/budgets",
        json!({
            "user_id":lab.a,"enforcement":"hard","monthly_usd":0.00001
        }),
    )
    .await;
    let (feed, response) = begin(&mut lab).await;
    lab.denied(lab.stt(), 429).await;
    feed.data(&json!({"choices":[{"delta":{"tool_calls":[
        {"index":0,"id":"call_0","type":"function","function":{"name":"lookup","arguments":"{}"}}
    ]}}]}))
    .await;
    let text = format!("data: {}\r\n\r\n", report());
    for chunk in text.as_bytes().chunks(3) {
        feed.bytes(chunk).await;
    }
    feed.bytes(format!("data: {}\n\ndata: [DO", report()).as_bytes())
        .await;
    feed.bytes(b"NE]\r\n\r\n").await;
    let rest = timeout(WAIT, response.text()).await.unwrap().unwrap();
    assert!(rest.contains("call_0"));
    assert!(rest.ends_with("data: [DONE]\n\n"));
    assert_eq!(rest.matches("cached_tokens").count(), 1);
    assert_eq!(lab.count(), 1);
    let rows = lab.rows(&lab.alice).await;
    assert_eq!(
        rows,
        json!([{"user_id":lab.a,"group_slug":null,"service":"llm","input_units":10,
        "output_units":4,"cached_units":2,"cost_usd":0.000033,"cost_nok":0.00033}])
    );
    lab.denied(lab.chat("europe", true), 429).await;
}

#[tokio::test]
async fn no_done_marker_when_the_meter_is_absent_invalid_or_conflicting() {
    for (tail, expected) in [
        ("data: [DONE]\n\n".to_owned(), 0),
        ("data: {\"usage\":{}}\n\ndata: [DONE]\n\n".to_owned(), 0),
        (
            format!("data: {{\"error\":\"{SECRET}\"}}\n\ndata: [DONE]\n\n"),
            0,
        ),
        (format!("data: {}\n\n", report()), 1),
        (
            format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                report(),
                json!({"usage":{"prompt_tokens":10,"completion_tokens":5,
                "prompt_tokens_details":{"cached_tokens":2}}})
            ),
            1,
        ),
    ] {
        let mut lab = Lab::new().await;
        let (feed, response) = begin(&mut lab).await;
        feed.bytes(tail.as_bytes()).await;
        drop(feed);
        expect_incomplete(response).await;
        assert_eq!(lab.count(), expected);
    }
}

#[tokio::test]
async fn completion_after_the_client_disconnects_is_still_settled() {
    let mut lab = Lab::new().await;
    let (feed, response) = begin(&mut lab).await;
    drop(response);
    feed.data(&json!({"choices":[{"delta":{"content":"after disconnect"}}]}))
        .await;
    feed.data(&report()).await;
    feed.done().await;
    lab.wait_for_charge().await;
}

#[tokio::test]
async fn revoked_stream_stops_delivery_but_accounts_for_the_final_provider_report() {
    let mut lab = Lab::new().await;
    let (feed, mut response) = begin(&mut lab).await;
    lab.state
        .db
        .write(|conn| {
            conn.execute("UPDATE tokens SET revoked=1 WHERE user_id=?1", [&lab.a])?;
            Ok(())
        })
        .unwrap();
    feed.data(&json!({"choices":[{"delta":{"content":"withheld"}}]}))
        .await;
    // begin drained the first event. Reading the entire remaining body would
    // discard any bytes delivered before a later transport error.
    let next = timeout(WAIT, response.chunk()).await.unwrap();
    assert!(
        next.is_err(),
        "expected an immediate stream error after revocation"
    );
    feed.data(&report()).await;
    feed.done().await;
    lab.wait_for_charge().await;
    lab.denied(lab.stt(), 401).await;
}

#[tokio::test]
async fn offboard_discards_already_queued_chat_and_success_without_losing_the_bill() {
    use tower::ServiceExt;
    let mut lab = Lab::new().await;
    let raw = settings(&lab.provider, lab.file.to_str().unwrap()).to_string();
    let router = routes(Some(Config::parse(&raw).unwrap())).with_state(lab.state.clone());
    let request = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {}", lab.alice))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(chat("europe", true).to_string()))
        .unwrap();
    let task = tokio::spawn(router.oneshot(request));
    let observed = timeout(WAIT, lab.observed.recv()).await.unwrap().unwrap();
    let feed = Feed::connect(observed);
    let response = timeout(WAIT, task).await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), 200);
    // Deliberately do not poll the response body until after revocation.
    feed.data(&json!({"choices":[{"delta":{"content":"queued"}}]}))
        .await;
    feed.data(&report()).await;
    feed.done().await;
    drop(feed);
    lab.wait_for_charge().await;
    // The provider must release the hold even for a stalled downstream consumer.
    timeout(WAIT, async {
        loop {
            let pending: i64 = lab
                .state
                .db
                .with_conn(|db| {
                    Ok(db.query_row("SELECT count(*) FROM usage_inflight", [], |row| row.get(0))?)
                })
                .unwrap();
            if pending == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    lab.state
        .http_client
        .post(format!("{}/v1/users/{}/offboard", lab.org, lab.a))
        .bearer_auth(&lab.owner)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut stream = response.into_body().into_data_stream();
    assert!(
        matches!(
            futures_util::StreamExt::next(&mut stream).await,
            Some(Err(_))
        ),
        "queued output escaped after the member was offboarded"
    );
    assert_eq!(lab.count(), 1);
}
