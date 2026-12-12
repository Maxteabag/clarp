use clarp_core::catalog::{selected_tier, tier_label, tiers};
use clarp_core::host_mode::HostModeInfo;
use clarp_core::i18n::translate_in;
use clarp_core::protocol::Agent;
use serde_json::json;

#[test]
fn snapshot_then_profile_then_neutral_after_a_live_switch() {
    let options = tiers(&[
        json!({"id":"region-a","label":"Côte nord","default":true}),
        json!({"id":"region-b","label":"研究"}),
        json!({"id":"private-id","upstream_model":"internal"}),
    ]);
    let mut agent = Agent::from_json(
        json!({
            "session":"first", "backend":"gateway", "model":"region-a",
            "model_label":"Équipe", "effort":"high"
        })
        .as_object()
        .unwrap(),
    );
    let label = |agent: &Agent| tier_label(&options, &agent.model, &agent.model_label);
    assert_eq!(label(&agent), "Équipe");
    agent.patch(json!({"effort":"low"}).as_object().unwrap());
    assert_eq!(label(&agent), "Équipe");
    agent.patch(json!({"model":"region-b"}).as_object().unwrap());
    assert_eq!(label(&agent), "研究");
    agent.patch(json!({"model":"private-id"}).as_object().unwrap());
    assert_eq!(label(&agent), "Tier");
    agent.patch(
        json!({"model":"past", "model_label":"Pod Gateway"})
            .as_object()
            .unwrap(),
    );
    assert_eq!(label(&agent), "Tier");
    agent.patch(
        json!({"model":"new", "model_label":"R&D"})
            .as_object()
            .unwrap(),
    );
    assert_eq!(label(&agent), "R&D");
}

#[test]
fn explicit_per_tier_support_controls_effort_even_with_legacy_fields() {
    let info = json!({"host_mode":"managed","routing_profiles":[
        {"id":"old","supported_efforts":["high"],"default_effort":"high"},
        {"id":"on","supports_effort":true,"default":true},
        {"id":"limited","supports_effort":true,"supported_efforts":["high","invalid","high"]},
        {"id":"off","supports_effort":false,"supported_efforts":["low"]},
        {"id":"invalid","supports_effort":"true"},
        {"id":"empty","supports_effort":true,"supported_efforts":[]}
    ]});
    let parsed = HostModeInfo::from_server_info(info.as_object().unwrap());
    let enabled = selected_tier(&parsed.tiers, "").unwrap();
    assert_eq!(enabled.id, "on");
    assert_eq!(enabled.efforts, ["low", "medium", "high"]);
    assert_eq!(enabled.default_effort, "medium");
    assert_eq!(parsed.tiers[2].efforts, ["high"]);
    for index in [0, 3, 4, 5] {
        assert!(parsed.tiers[index].effort_choices().is_empty());
        assert!(parsed.tiers[index].default_effort.is_empty());
    }
}

#[test]
fn tier_fragments_load_in_every_shipped_language() {
    for (lang, expected) in [
        ("nb", "Nivå"),
        ("es", "Nivel"),
        ("fr", "Niveau"),
        ("hi", "स्तर"),
        ("zh-Hans", "级别"),
    ] {
        assert_eq!(translate_in(lang, "", "Tier", "", None, &[]), expected);
        let translate = |text| translate_in(lang, "", text, "", None, &[]);
        assert_eq!(
            translate("Agent profile…"),
            format!("{}…", translate("Agent profile"))
        );
        assert_eq!(translate("EFFORT"), translate("Effort").to_uppercase());
        assert_ne!(
            translate_in(lang, "", "No tiers available", "", None, &[]),
            "No tiers available"
        );
    }
}

#[test]
fn quota_warnings_preserve_the_reason_but_only_name_tiers() {
    let now = clarp_core::protocol::parse_iso_date("2026-01-03T12:00:00Z").unwrap();
    let agent = Agent::from_json(
        json!({"backend":"gateway","backend_quota":{
            "state":"exhausted","provider_id":"gateway","fallback_model":"other-id"
        }})
        .as_object()
        .unwrap(),
    );
    let choices = tiers(&[json!({"id":"other-id","label":"Reserve"})]);
    assert_eq!(
        agent.quota_notice_for(now, Some("Atelier"), &choices),
        "Atelier is out of quota  ·  runs on Reserve"
    );
    assert_eq!(
        agent.quota_meter_for(now, Some("Atelier")),
        Some(("Atelier limit reached".into(), true))
    );
}

#[test]
fn managed_status_retains_availability_and_ordinary_words() {
    let status = |line| clarp_core::catalog::tier_status(line, "gateway", "local");
    assert_eq!(status("Reading local files"), None);
    assert_eq!(status("Gateway · old-id").as_deref(), Some(""));
    assert_eq!(
        status("Working · gateway · old-id · high").as_deref(),
        Some("Working")
    );
    assert_eq!(status("Gateway · local · high").as_deref(), Some(""));
    assert_eq!(
        status("Working · gateway · local").as_deref(),
        Some("Working")
    );
    assert_eq!(
        status("Gateway unavailable · 20 s").as_deref(),
        Some("Tier unavailable · 20 s")
    );
}

#[test]
fn legacy_service_prefixes_cannot_reintroduce_a_retired_profile() {
    let options = tiers(&[json!({"id":"north-id","label":"Nordlys"})]);
    for old in [
        "Pod Gateway",
        "Managed Gateway",
        "Managed_Gateway",
        "managed    GATEWAY",
    ] {
        assert_eq!(tier_label(&options, "north-id", old), "Nordlys");
        let status = format!("Working · {old} · private/retired · high");
        assert_eq!(
            clarp_core::catalog::tier_status(&status, "gateway", "north-id").as_deref(),
            Some("Working"),
            "{old}"
        );
    }
    assert_eq!(
        tier_label(&options, "north-id", "Gatewayhouse"),
        "Gatewayhouse"
    );
    assert_eq!(
        clarp_core::catalog::tier_status("Working on Gatewayhouse", "gateway", "north-id"),
        None
    );
}
