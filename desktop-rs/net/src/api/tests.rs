use super::{EtagCache, is_coalesceable_get, traffic_route};
use reqwest::header::HeaderValue;
use url::Url;

#[test]
fn the_updates_routes_are_counted_and_nothing_else() {
    let route = |path: &str| traffic_route(&Url::parse(&format!("http://h{path}")).unwrap());
    assert_eq!(route("/artifacts?limit=50&order=updated&representation=flat-v1"), Some("artifacts"));
    assert_eq!(route("/artifacts/a%2Fb?representation=flat-v1"), Some("artifact"));
    assert_eq!(route("/artifacts/a/events"), None);
    assert_eq!(route("/attention"), Some("attention"));
    assert_eq!(route("/background-jobs"), Some("jobs"));
    assert_eq!(route("/background-jobs/j1"), None);
    assert_eq!(route("/log"), None);
}

#[test]
fn coalesceable_routes_exclude_boundary_fenced_reads() {
    let ok = |path: &str| is_coalesceable_get(&Url::parse(&format!("http://h{path}")).unwrap());
    assert!(ok("/agents/snapshot"));
    assert!(ok("/agents/rachel"));
    assert!(ok("/artifacts?limit=50"));
    assert!(!ok("/artifacts/a1"));
    assert!(ok("/attention"));
    assert!(ok("/attention/inbox"));
    assert!(ok("/background-jobs"));
    assert!(ok("/agent-model-options"));
    assert!(ok("/backend-usage"));
    assert!(ok("/notification-settings"));
    assert!(ok("/coordination-settings"));
    assert!(ok("/lane-settings"));
    assert!(ok("/send-settings"));
    assert!(ok("/orchestrator/settings"));
    assert!(ok("/voices?for=rachel"));
    assert!(ok("/teams"));
    assert!(ok("/intentions"));
    assert!(ok("/dashboards"));
    assert!(!ok("/dashboards/fleet-health"));
    assert!(!ok("/live?session=rachel"));
    assert!(!ok("/log?session=rachel&limit=100"));
    assert!(!ok("/search?q=hello"));
}

#[test]
fn etag_cache_evicts_lru_and_enforces_byte_budget() {
    let mut cache = EtagCache::new(2, 10, 8);
    cache.insert("a".into(), HeaderValue::from_static("\"1\""), 1u32, 4);
    cache.insert("b".into(), HeaderValue::from_static("\"2\""), 2u32, 4);
    assert_eq!(cache.hit("a", None), Some(1));
    // Inserting c (4 bytes) exceeds both max_entries and max_bytes; b is LRU.
    cache.insert("c".into(), HeaderValue::from_static("\"3\""), 3u32, 4);
    assert_eq!(cache.etag("b"), None);
    assert_eq!(cache.etag("a"), Some(HeaderValue::from_static("\"1\"")));
    assert_eq!(cache.etag("c"), Some(HeaderValue::from_static("\"3\"")));
    // Oversized entry is never cached and removes stale key if present.
    cache.insert("a".into(), HeaderValue::from_static("\"big\""), 9u32, 9);
    assert_eq!(cache.etag("a"), None);
}
