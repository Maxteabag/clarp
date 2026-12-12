use super::{meter::Meter, Config};
use serde_json::{json, Value};

pub(super) fn settings() -> Value {
    json!({"project":"test-project", "max_seconds":60, "token_file":"/test-only",
       "prices":{
        "usd":{"input_text":1000000,"input_audio":2000000,"output_text":3000000,"output_audio":4000000,"cached_text":500000,"cached_audio":1000000},
        "nok":{"input_text":2000000,"input_audio":4000000,"output_text":6000000,"output_audio":8000000,"cached_text":1000000,"cached_audio":2000000}
    }})
}

pub(super) fn snapshot() -> Value {
    json!({"usageMetadata":{
        "promptTokenCount":9,"promptTokensDetails":[{"modality":"TEXT","tokenCount":5},{"modality":"AUDIO","tokenCount":4}],
        "responseTokenCount":2,"responseTokensDetails":[{"modality":"AUDIO","tokenCount":2}],
        "cachedContentTokenCount":2,"cacheTokensDetails":[{"modality":"TEXT","tokenCount":2}],
        "totalTokenCount":11
    }})
}

#[test]
fn pinned_config_rejects_ambiguous_prices_and_project_paths() {
    let config = Config::parse(&settings().to_string()).unwrap();
    assert_eq!(config.endpoint(),"wss://europe-west4-aiplatform.googleapis.com/ws/google.cloud.aiplatform.v1.LlmBidiService/BidiGenerateContent");
    for invalid in [json!("test/../global"), json!(""), json!("a@b.example")] {
        let mut value = settings();
        value["project"] = invalid;
        assert!(Config::parse(&value.to_string()).is_none());
    }
    for invalid in [json!(null), json!(-10), json!(0.3), json!(0)] {
        let mut value = settings();
        value["prices"]["nok"]["output_audio"] = invalid;
        assert!(Config::parse(&value.to_string()).is_none());
    }
    let mut value = settings();
    value["endpoint"] = json!("ws://localhost");
    assert!(Config::parse(&value.to_string()).is_none());
}

#[test]
fn repeats_and_cumulative_reports_inside_one_turn_then_rebilled_history() {
    let prices = Config::parse(&settings().to_string()).unwrap().prices;
    let mut meter = Meter::new();
    let first = meter.observe(&snapshot(), &prices).unwrap().unwrap();
    assert_eq!(
        (
            first.input,
            first.output,
            first.cached,
            first.usd,
            first.nok
        ),
        (9, 2, 2, 20, 40)
    );
    assert!(meter.observe(&snapshot(), &prices).unwrap().is_none());
    let last = json!({"server_content":{"turn_complete":true},"usage_metadata":{
        "prompt_token_count":9,"prompt_tokens_details":[{"modality":"AUDIO","token_count":4},{"modality":"TEXT","token_count":5}],
        "response_token_count":3,"response_tokens_details":[{"modality":"TEXT","token_count":1},{"modality":"AUDIO","token_count":2}],
        "cached_content_token_count":2,"cache_tokens_details":[{"modality":"TEXT","token_count":2}]
    }});
    let more = meter.observe(&last, &prices).unwrap().unwrap();
    assert_ne!(first.event_id, more.event_id);
    assert_eq!(
        (more.input, more.output, more.cached, more.usd, more.nok),
        (0, 1, 0, 3, 6)
    );
    assert!(meter.observe(&last, &prices).unwrap().is_none());
    meter
        .observe(
            &json!({"serverContent":{"modelTurn":{"parts":[]}}}),
            &prices,
        )
        .unwrap();
    let next = meter.observe(&last, &prices).unwrap().unwrap();
    assert_eq!(
        (next.input, next.output, next.cached, next.usd, next.nok),
        (9, 3, 2, 23, 46)
    );
}

#[test]
fn carry_over_fractional_micros_and_count_audio_cache_once() {
    let prices = Config::parse(&settings().to_string()).unwrap().prices;
    let mut meter = Meter::new();
    for (n, usd) in [(1, 1), (2, 0), (3, 1)] {
        let frame = json!({"usageMetadata":{"promptTokensDetails":[{"modality":"TEXT","tokenCount":n}],"cachedContentTokenCount":n}});
        let event = meter.observe(&frame, &prices).unwrap().unwrap();
        assert_eq!((event.usd, event.nok, event.cached), (usd, 1, 1));
    }
    let frame = json!({"usageMetadata":{"promptTokensDetails":[{"modality":"AUDIO","tokenCount":5}],
        "cacheTokensDetails":[{"modality":"AUDIO","tokenCount":2}],
        "candidatesTokensDetails":[{"modality":"TEXT","tokenCount":1}],"thoughtsTokenCount":1}});
    let event = Meter::new().observe(&frame, &prices).unwrap().unwrap();
    assert_eq!(
        (
            event.input,
            event.output,
            event.cached,
            event.usd,
            event.nok
        ),
        (5, 2, 2, 14, 28)
    );
}

#[test]
fn reject_unknown_or_unpriceable_usage_and_overflow() {
    let prices = Config::parse(&settings().to_string()).unwrap().prices;
    for metadata in [
        json!({"promptTokenCount":5}),
        json!({"promptTokensDetails":[{"modality":"VIDEO","tokenCount":4}]}),
        json!({"promptTokensDetails":[{"modality":"TEXT","tokenCount":-1}]}),
        json!({"promptTokensDetails":[{"modality":"TEXT","tokenCount":1}],"cachedContentTokenCount":2}),
        json!({"responseTokensDetails":[{"modality":"AUDIO","tokenCount":i64::MAX}]}),
        json!({"totalTokenCount":5}),
        json!({"promptTokenCount":1.7}),
        json!({"toolUsePromptTokenCount":1}),
    ] {
        assert!(Meter::new()
            .observe(&json!({"usageMetadata":metadata}), &prices)
            .is_err());
    }
    let mut meter = Meter::new();
    meter.observe(&snapshot(), &prices).unwrap();
    let mut changed = snapshot();
    changed["usageMetadata"]["cachedContentTokenCount"] = json!(3);
    changed["usageMetadata"]["cacheTokensDetails"][0]["tokenCount"] = json!(3);
    assert!(meter.observe(&changed, &prices).is_err());
}
