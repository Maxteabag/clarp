use super::*;
use serde_json::json;

#[test]
fn story_video_cap_accepts_up_to_90s_and_refuses_over_cap() {
    let published = MediaBook::default();

    let mut ok_payload = Map::new();
    ok_payload.insert("url".to_string(), json!("/media/clip-ok"));
    ok_payload.insert("mime_type".to_string(), json!("video/mp4"));
    ok_payload.insert(
        "duration_ms".to_string(),
        json!(MAX_STORY_VIDEO_DURATION_MS),
    );
    assert!(require_payload("story", &ok_payload, &published).is_ok());

    let mut over_payload = Map::new();
    over_payload.insert("url".to_string(), json!("/media/clip-long"));
    over_payload.insert("mime_type".to_string(), json!("video/mp4"));
    over_payload.insert(
        "duration_ms".to_string(),
        json!(MAX_STORY_VIDEO_DURATION_MS + 1),
    );
    let refused = require_payload("story", &over_payload, &published);
    assert!(refused.is_err());
    if let Err(err) = refused {
        assert!(
            err.message.contains("90s"),
            "unexpected error: {}",
            err.message
        );
        assert!(
            err.message.contains("--split"),
            "unexpected error: {}",
            err.message
        );
    }

    // Image stories are unaffected even if duration_ms is set.
    let mut img_payload = Map::new();
    img_payload.insert("url".to_string(), json!("/media/shot.png"));
    img_payload.insert("mime_type".to_string(), json!("image/png"));
    img_payload.insert("duration_ms".to_string(), json!(120_000));
    assert!(require_payload("story", &img_payload, &published).is_ok());
}
