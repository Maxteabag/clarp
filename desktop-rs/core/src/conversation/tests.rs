use super::*;

mod version_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn durable_version_skips_unchanged_deltas_and_transient_activity() {
        let mut c = Conversation::new();
        c.open_session("rachel");
        let tail = json!({
            "conversation_id": "c-1",
            "latest_revision": 2,
            "has_more": false,
            "turns": [
                {"id": "m1", "role": "user", "text": "hi", "revision": 1, "timestamp": "2026-11-25T10:00:00Z"},
                {"id": "m2", "role": "assistant", "text": "hello", "revision": 2, "timestamp": "2026-11-25T10:00:01Z"}
            ]
        });
        c.apply_log(tail.as_object().unwrap(), LoadKind::Tail);
        let v_after_tail = c.version();
        let dv_after_tail = c.durable_version();

        // Empty delta with same revision must not bump durable_version or version.
        let empty_delta = json!({"conversation_id": "c-1", "latest_revision": 2, "turns": []});
        c.apply_log(empty_delta.as_object().unwrap(), LoadKind::Delta);
        assert_eq!(c.version(), v_after_tail);
        assert_eq!(c.durable_version(), dv_after_tail);

        // Identical row re-delivered in tail must not bump version or durable_version.
        c.apply_log(tail.as_object().unwrap(), LoadKind::Tail);
        assert_eq!(c.version(), v_after_tail);
        assert_eq!(c.durable_version(), dv_after_tail);

        // Transient activity bumps version (for presentation) but not durable_version.
        c.show_transient_thinking("Rachel");
        assert!(c.version() > v_after_tail);
        assert_eq!(c.durable_version(), dv_after_tail);
    }
}
