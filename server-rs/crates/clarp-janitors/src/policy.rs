//! Pure janitor model-policy inspection helpers.

use serde_json::{Map, Value};

/// Returns `true` when a janitor model-policy `configuration.model_chain` mentions a provider
/// whose canonical ID equals `target_canonical_id`.
pub fn policy_mentions_provider(
    configuration: &Value,
    target_canonical_id: &str,
    canonicalize: impl Fn(&str) -> &str,
) -> bool {
    configuration["model_chain"]
        .as_array()
        .is_some_and(|chain| {
            chain.iter().any(|model| {
                model["provider"]
                    .as_str()
                    .is_some_and(|provider| canonicalize(provider) == target_canonical_id)
            })
        })
}

/// Extracts the frozen managed model override for a scheduled run when its `effective_chain`
/// comes from the global model policy and its first entry matches `member_backend`.
pub fn frozen_managed_model(
    run_configuration: &Map<String, Value>,
    member_backend: &str,
) -> Option<String> {
    let frozen = run_configuration.get("effective_chain")?;
    let first = &frozen["chain"][0];
    (frozen["source"] == "global" && first["provider"] == member_backend)
        .then(|| first["model"].as_str().map(str::to_owned))
        .flatten()
}
