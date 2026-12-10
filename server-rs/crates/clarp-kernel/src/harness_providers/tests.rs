use super::*;

#[test]
fn streaming_catalogue_strips_unused_fields_and_preserves_listing_and_models() {
    let raw = br#"{
        "openrouter": {
            "name": "OpenRouter",
            "doc": "https://openrouter.ai",
            "env": ["OPENROUTER_API_KEY"],
            "npm": "@openrouter/ai-sdk-provider",
            "api": "https://openrouter.ai/api/v1",
            "models": {
                "deepseek/deepseek-r1": {
                    "name": "DeepSeek R1",
                    "cost": {"input": 0.55, "output": 2.19, "cache_read": 0.14},
                    "limit": {"context": 163840, "output": 8192},
                    "modalities": {"input": ["text"], "output": ["text"]},
                    "variants": {
                        "low": {"reasoningEffort": "low"},
                        "high": {"reasoningEffort": "high"},
                        "ignored_effort": {"x": 1}
                    }
                },
                "plain-model": {
                    "name": "Plain",
                    "variants": {"unknown_only": {}}
                },
                "non_object_detail": "ignored"
            }
        },
        "not_a_provider": ["ignored"]
    }"#;

    let cat = catalogue(Some(raw));
    assert_eq!(cat.len(), 1);
    let or = cat.get("openrouter").unwrap().as_object().unwrap();
    assert!(or.get("npm").is_none());
    assert!(or.get("api").is_none());
    let r1 = or["models"]["deepseek/deepseek-r1"].as_object().unwrap();
    assert!(r1.get("cost").is_none());
    assert!(r1.get("limit").is_none());
    assert!(r1.get("modalities").is_none());

    let types = Map::new();
    let methods = Map::new();
    let env = |_: &str| false;
    let read = Read {
        catalogue: &cat,
        types: &types,
        methods: &methods,
        env: &env,
    };
    let listed = listing("deepseek", &read, json!({}), true);
    assert_eq!(listed["providers"][0]["id"], "openrouter");
    assert_eq!(listed["providers"][0]["model_count"], 3);

    let picked = models(&json!("opencode"), &json!("openrouter"), &cat).unwrap();
    let rows = picked["models"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    let r1_row = rows
        .iter()
        .find(|r| r["id"] == "openrouter/deepseek/deepseek-r1")
        .unwrap();
    assert_eq!(r1_row["supported_efforts"], json!(["low", "high"]));
    let plain_row = rows
        .iter()
        .find(|r| r["id"] == "openrouter/plain-model")
        .unwrap();
    assert_eq!(plain_row["supported_efforts"], json!([]));
    let non_obj_row = rows
        .iter()
        .find(|r| r["id"] == "openrouter/non_object_detail")
        .unwrap();
    assert_eq!(non_obj_row["supported_efforts"], Value::Null);

    assert!(catalogue(Some(b"[1, 2, 3]")).is_empty());
    assert!(catalogue(Some(b"{\"a\":{}} trailing")).is_empty());

    let streamed = catalogue_reader(std::io::Cursor::new(raw.as_slice()));
    assert_eq!(streamed, cat);
    assert!(catalogue_reader(std::io::Cursor::new(b"[1, 2, 3]".as_slice())).is_empty());
}
