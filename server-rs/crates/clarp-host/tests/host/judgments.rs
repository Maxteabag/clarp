//! Judgment model provider settings and OpenAI decision-model dispatch.
//! One file a piece, declared in `host.rs`.

use super::*;

#[test]
fn judgments_settings_and_openai_decision_model_dispatch() {
    let place = Place::new("judgments-openai");
    let host = place.start_in(
        "judgments-openai-token",
        &[],
        &[("OPENAI_API_KEY", "sk-unit-test"), ("TYPESAFE_API_KEY", "")],
    );
    let initial = host.get("/judgments/settings");
    assert_eq!(initial["settings"]["provider"], "auto");
    assert_eq!(initial["settings"]["effective_provider"], "openai");
    assert_eq!(initial["settings"]["effective_model"], "gpt-4.1-nano");
    assert_eq!(initial["settings"]["credential"], "OPENAI_API_KEY");
    assert_eq!(initial["settings"]["credential_present"], true);
    let providers = initial["available_providers"].as_array().unwrap();
    let openai = providers.iter().find(|p| p["id"] == "openai").unwrap();
    assert_eq!(openai["available"], true);
    let typesafe = providers.iter().find(|p| p["id"] == "typesafe").unwrap();
    assert_eq!(typesafe["available"], false);
    assert!(
        !typesafe["label"].as_str().unwrap().contains("Jev"),
        "user-facing label should not expose Jev: {typesafe}"
    );
    let models = initial["recommended_models"].as_array().unwrap();
    assert!(models.iter().any(|m| m["id"] == "gpt-4.1-nano"));
    assert!(models.iter().any(|m| m["id"] == "claude-haiku-4-5"));
    assert!(models.iter().any(|m| m["id"] == "gemini-2.5-flash-lite"));

    let (status, bad) = host.ask(
        "POST",
        "/judgments/settings",
        Some(&json!({"provider": "bogus"})),
    );
    assert_eq!(status, 400);
    assert_eq!(bad["error"], "unknown judgment provider: bogus");

    let aliased = host.post("/judgments/settings", json!({"provider": "jev"}));
    assert_eq!(aliased["settings"]["provider"], "typesafe");
    assert_eq!(aliased["settings"]["credential_present"], false);

    let updated = host.post(
        "/judgments/settings",
        json!({
            "enabled": true,
            "provider": "openai",
            "model": "gpt-4o-mini",
            "sites": { "junk": true, "labels": true }
        }),
    );
    assert_eq!(updated["ok"], true);
    assert_eq!(updated["settings"]["provider"], "openai");
    assert_eq!(updated["settings"]["effective_provider"], "openai");
    assert_eq!(updated["settings"]["model"], "gpt-4o-mini");
    assert_eq!(updated["settings"]["effective_model"], "gpt-4o-mini");
    assert_eq!(updated["settings"]["credential_present"], true);
    drop(host);
}
