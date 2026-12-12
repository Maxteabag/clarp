//! Catalog changes, raw service approval and peer-scoped routing against
//! isolated loopback fixtures with matching session names.
mod common;

use clarp_core::settings::Settings;
use common::{Driver, Host};
use serde_json::json;

#[test]
fn only_host_offered_services_and_the_owning_hosts_tiers_are_selectable() {
    // SAFETY: the sole test in this binary, before any runtime starts.
    unsafe { std::env::set_var("CLARP_PEER_TOKEN", "probe-token") };
    let primary = Host::start_fixture("tier-primary", "tier_host.py", &[]);
    let peer = Host::start_fixture("tier-peer", "tier_host.py", &[]);
    peer.control("/__control/server-id", json!({"server_id":"satellite"}));
    peer.control("/__control/catalog", json!({"providers":{"gateway":{"models":[
        {"id":"desk","label":"Remote"},
        {"id":"research","label":"Remote lab","supports_effort":false,"supported_efforts":["high"]}
    ]}}}));
    let mut settings = Settings::in_memory();
    clarp_core::hosts::remember(&mut settings, &peer.base, "Satellite");
    settings.set(clarp_core::all_hosts::SETTING, true);
    let mut d = Driver::with_settings(&primary.base, settings);
    d.connect();
    let other = "@satellite/rachel";
    d.until("separate catalogs", |e| {
        e.model_catalog_loaded()
            && e.roster().find(other).is_some()
            && e.session_tiers(other)
                .first()
                .is_some_and(|t| t.label == "Remote")
    });
    assert_eq!(
        d.engine.backend_options(),
        [json!({"id":"gateway","label":"Tier"})]
    );
    assert_eq!(d.engine.quick_start_backend(), "gateway");
    assert_eq!(d.engine.launch_tier_label(""), "Atelier");
    assert_eq!(d.engine.tier_effort("rachel", "research", "high"), "high");
    assert_eq!(d.engine.tier_effort(other, "research", "high"), "");
    assert!(!d.engine.start_anonymous_agent("custom", "", ""));
    d.engine.set_agent_llm(other, "research", "high");
    d.until("peer selection", |e| {
        e.roster()
            .find(other)
            .is_some_and(|agent| agent.model == "research")
    });
    assert_eq!(
        peer.requests("POST", "/agent-llm")[0]["body"],
        json!({"session":"rachel","model":"research","effort":""})
    );
    assert!(primary.requests("POST", "/agent-llm").is_empty());
    assert_eq!(
        d.engine
            .session_tier_label(d.engine.roster().find(other).unwrap())
            .as_deref(),
        Some("Remote lab")
    );

    primary.control("/__control/catalog", json!({"providers":{
        "gateway":{"label":"Gateway","models":[{"id":"desk","label":"Atelier"}]},
        "custom":{"label":"Private service","models":[{"id":"my-model","supported_efforts":["high"]}]},
        "hidden":{"hidden":true}
    }}));
    d.engine.reconnect();
    d.until("approved catalog", |e| {
        e.connected() && e.backend_options().len() == 2
    });
    assert!(!d.engine.uses_tiers("", "custom"));
    assert!(d.engine.uses_tiers("", "hidden"));
    assert!(d.engine.start_anonymous_agent("custom", "my-model", "high"));
    d.until("service selection", |_| {
        !primary.requests("POST", "/agents").is_empty()
    });
    let request = &primary.requests("POST", "/agents")[0]["body"];
    assert_eq!(request["backend"], "custom");
    assert_eq!(request["model"], "my-model");
    assert_eq!(request["effort"], "high");
}
