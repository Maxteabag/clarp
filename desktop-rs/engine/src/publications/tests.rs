use super::*;
use super::book::*;
    
    use serde_json::json;

    fn image(id: &str, at: i64) -> Value {
        json!({"asset_id": id, "mime_type": "image/png", "caption": format!("pic {id}"), "created_at": at, "session": "s"})
    }

    fn artifact(id: &str, kind: &str, at: i64, extra: Value) -> Value {
        let mut row = json!({"artifact_id": id, "type": kind, "title": format!("t {id}"), "created_at": at, "session": "s"});
        if let (Some(row), Some(extra)) = (row.as_object_mut(), extra.as_object()) {
            row.extend(extra.clone());
        }
        row
    }

    #[test]
    fn a_file_and_its_artifact_are_one_item_under_the_files_key() {
        let media = [image("a1", 10)];
        let artifacts = [artifact("x", "file", 12, json!({"url": "/media/a1", "mime_type": "image/png", "file_name": "p.png"}))];
        let items = merge(&media, &artifacts, None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key, "media:a1");
        assert_eq!(items[0].kind, Kind::Image);
        assert_eq!(items[0].artifact_id, "x");
        assert_eq!(items[0].title, "t x");
    }

    #[test]
    fn two_artifacts_naming_one_recording_keep_the_newer() {
        let artifacts = [
            artifact("old", "audio", 5, json!({"url": "/media/r", "mime_type": "audio/mpeg"})),
            artifact("new", "audio", 9, json!({"url": "/media/r", "mime_type": "audio/mpeg"})),
        ];
        let items = merge(&[], &artifacts, None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].artifact_id, "new");
        assert_eq!(items[0].kind, Kind::Audio);
    }

    #[test]
    fn newest_first_and_nothing_below_the_horizon() {
        let media = [image("a", 30), image("b", 10)];
        let artifacts = [artifact("d", "document", 20, json!({"content": "x"}))];
        let all = merge(&media, &artifacts, None);
        assert_eq!(all.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(), ["media:a", "artifact:d", "media:b"]);
        let held = merge(&media, &artifacts, Some(20));
        assert_eq!(held.iter().map(|i| i.key.as_str()).collect::<Vec<_>>(), ["media:a", "artifact:d"]);
    }

    #[test]
    fn duplicates_with_different_times_merge_the_same_in_any_order() {
        let media = vec![image("a1", 10), image("b", 40)];
        let artifacts = vec![
            artifact("f-old", "file", 30, json!({"url": "/media/files/a1", "mime_type": "image/png", "size_bytes": 7})),
            artifact("f-new", "file", 50, json!({"url": "/media/a1", "mime_type": "image/png"})),
            artifact("f-tie", "file", 50, json!({"asset_id": "a1", "mime_type": "image/png"})),
            artifact("doc", "document", 40, json!({"content": "x"})),
        ];
        let expected = merge(&media, &artifacts, None);
        let keys: Vec<&str> = expected.iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["media:a1", "media:b", "artifact:doc"], "newest first; a tie in time goes by key");
        let a1 = &expected[0];
        assert_eq!((a1.artifact_id.as_str(), a1.created_at, a1.kind, a1.bytes), ("f-tie", 50, Kind::Image, 7), "newest artifact (ties by id) with the newest time");
        assert_eq!(a1.media_path().as_deref(), Some("/media/a1"), "the listed file's own path");
        // Every order the rows could be read in gives the same list.
        let mut media_rev = media.clone();
        media_rev.reverse();
        for shift in 0..artifacts.len() {
            let mut rows = artifacts.clone();
            rows.rotate_left(shift);
            assert_eq!(merge(&media, &rows, None), expected, "rotation {shift}");
            rows.reverse();
            assert_eq!(merge(&media_rev, &rows, None), expected, "reversed rotation {shift}");
        }
    }

    #[test]
    fn kinds_follow_type_then_mime() {
        assert_eq!(kind_of("file", "application/pdf"), Kind::Document);
        assert_eq!(kind_of("file", "video/mp4"), Kind::Video);
        assert_eq!(kind_of("research", ""), Kind::Document);
        assert_eq!(kind_of("question", ""), Kind::Decision);
        assert_eq!(kind_of("plan", ""), Kind::Other);
        assert_eq!(kind_of("", "image/jpeg"), Kind::Image);
    }

    #[test]
    fn media_links_are_this_hosts_media_only() {
        assert_eq!(media_link(&json!({"url": "/media/abc-1"})).as_deref(), Some("abc-1"));
        assert_eq!(media_link(&json!({"asset_id": "z9"})).as_deref(), Some("z9"));
        assert_eq!(media_link(&json!({"url": "https://example.com/media/abc"})), None);
        assert_eq!(media_link(&json!({"url": "/media/../x"})), None);
        assert_eq!(media_link(&json!({"url": "/media/files/m1"})).as_deref(), Some("m1"), "an older Host's path");
        assert_eq!(media_link(&json!({"url": "//evil.example/media/x"})), None);
    }

    #[test]
    fn a_file_is_read_where_its_host_said_and_is_one_item_either_way() {
        let media = [json!({"asset_id": "m1", "mime_type": "image/png", "url": "/media/files/m1", "created_at": 5})];
        let artifacts = [artifact("x", "file", 9, json!({"url": "/media/m1", "mime_type": "image/png"}))];
        let items = merge(&media, &artifacts, None);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].media_path().as_deref(), Some("/media/files/m1"), "the listed file's own path stays");
        let alone = merge(&[], &[artifact("v", "video", 3, json!({"url": "/media/files/v1?x=1", "mime_type": "video/mp4"}))], None);
        assert_eq!(alone[0].key, "media:v1");
        assert_eq!(alone[0].media_path().as_deref(), Some("/media/files/v1"));
        let bare = merge(&[json!({"asset_id": "z", "mime_type": "image/png", "created_at": 1})], &[], None);
        assert_eq!(bare[0].media_path().as_deref(), Some("/media/z"));
    }

    #[test]
    fn the_horizon_is_the_newest_unfinished_frontier() {
        let mut book = Book::default();
        assert_eq!(book.horizon(), Some(i64::MAX), "nothing shows before both lists answered");
        book.media.oldest = Some(50);
        book.artifacts.oldest = Some(80);
        assert_eq!(book.horizon(), Some(80));
        book.artifacts.done = true;
        assert_eq!(book.horizon(), Some(50));
        book.media.done = true;
        assert_eq!(book.horizon(), None);
        assert!(book.exhausted());
    }

    fn page(key: &str, rows: Vec<Value>, cursor: &str) -> Object {
        let mut object = Object::new();
        object.insert(key.into(), Value::Array(rows));
        object.insert("next_before".into(), json!(cursor));
        object
    }

    fn book(kind: Option<Kind>) -> Book {
        Book { agent_id: "agent-1".into(), kind, want: WANT_STEP, ..Book::default() }
    }

    fn query(ask: &Ask, key: &str) -> Option<String> {
        ask.query.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn a_listed_image_takes_a_newer_artifacts_words_under_the_same_key() {
        let mut book = book(None);
        book.apply(true, &page("assets", vec![image("a1", 10)], ""));
        let docs: Vec<Value> = (0..ARTIFACT_PAGE as i64).map(|i| artifact(&format!("d{i}"), "document", 100 - i, json!({}))).collect();
        book.apply(false, &page("artifacts", docs, ""));
        assert!(book.items.iter().all(|i| i.key != "media:a1"), "the image waits below the artifacts' horizon");
        let older = vec![artifact("f", "file", 20, json!({"url": "/media/a1", "mime_type": "image/png", "file_name": "a1.png"}))];
        book.apply(false, &page("artifacts", older, ""));
        let shown: Vec<&Publication> = book.items.iter().filter(|i| i.key == "media:a1").collect();
        assert_eq!(shown.len(), 1, "one item for the image and the artifact naming it");
        assert_eq!(shown[0].artifact_id, "f");
        assert_eq!(shown[0].title, "t f");
        assert_eq!(shown[0].kind, Kind::Image);
        assert_eq!(shown[0].created_at, 20, "it sorts by the newer of the two");
        assert!(book.exhausted());
    }

    #[test]
    fn the_artifacts_next_page_starts_below_the_oldest_read() {
        let mut book = book(None);
        book.media.done = true;
        let rows: Vec<Value> = (0..ARTIFACT_PAGE as i64).map(|i| artifact(&format!("x{i}"), "data", if i < 37 { 100 - i } else { 60 }, json!({}))).collect();
        book.apply(false, &page("artifacts", rows, ""));
        book.want = book.of_kind() + WANT_STEP;
        let asks = book.asks("s");
        assert_eq!(asks.len(), 1);
        assert_eq!(query(&asks[0], "created_to").as_deref(), Some("61"));
        assert_eq!(query(&asks[0], "offset").as_deref(), Some("3"), "the three at the oldest time are skipped");
        assert_eq!(query(&asks[0], "agent_id").as_deref(), Some("agent-1"));
        assert_eq!(query(&asks[0], "session"), None);
    }

    #[test]
    fn a_filter_with_nothing_yet_keeps_reading_until_both_lists_end() {
        let mut book = book(Some(Kind::Image));
        book.apply(true, &page("assets", vec![], ""));
        assert!(book.media.done);
        let docs: Vec<Value> = (0..ARTIFACT_PAGE as i64).map(|i| artifact(&format!("d{i}"), "document", 100 - i, json!({}))).collect();
        book.apply(false, &page("artifacts", docs, ""));
        assert_eq!(book.of_kind(), 0);
        assert!(book.state().has_more, "no image yet is not the end while the artifacts go on");
        let asks = book.asks("s");
        assert_eq!(asks.len(), 1, "the artifacts are read on by themselves");
        assert!(!asks[0].media);
        book.apply(false, &page("artifacts", vec![artifact("v", "video", 5, json!({"url": "/media/v1", "mime_type": "video/mp4"}))], ""));
        assert!(book.exhausted());
        assert!(!book.state().has_more);
        assert!(book.asks("s").is_empty());
    }

    #[test]
    fn a_failed_list_is_not_the_end_and_holds_back_what_is_older() {
        let mut book = book(None);
        book.media.pending = Some("m".into());
        book.artifacts.pending = Some("a".into());
        book.apply(true, &page("assets", vec![image("a", 50), image("b", 5)], "c1"));
        assert_eq!(book.fail(false, "HTTP 500", 500, "Host error (HTTP 500)"), Failed::Stopped);
        let state = book.state();
        assert!(state.has_more);
        assert_eq!(state.artifacts_error, "Host error (HTTP 500)");
        assert_eq!(state.media_error, "");
        assert!(book.items.is_empty(), "nothing shows above what the failed list may still hold");
        assert!(book.asks("s").iter().all(|a| a.media), "the failed list is not asked again by itself");
        book.retry();
        assert!(book.asks("s").iter().any(|a| !a.media), "asking for older ones asks it again");
    }

    #[test]
    fn an_old_host_without_flat_rows_is_asked_in_full_and_one_without_media_has_none() {
        let mut book = book(None);
        assert_eq!(book.fail(false, "unsupported artifact representation", 400, "x"), Failed::Retry);
        assert!(book.plain);
        assert!(book.asks("s").iter().any(|a| !a.media && query(a, "representation").is_none()));
        assert_eq!(book.fail(true, "not found", 404, "x"), Failed::Absent);
        assert!(book.media.done);
        assert_eq!(book.state().media_error, "");
    }
