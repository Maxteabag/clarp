use super::*;

fn asset(id: &str, mime: &str, at: i64) -> Asset {
    Asset {
        asset_id: id.to_string(),
        session: "claire".to_string(),
        source_name: format!("{id}.bin"),
        sha256: "ab".repeat(32),
        extension: ".png".to_string(),
        mime_type: mime.to_string(),
        bytes: 3,
        width: None,
        height: None,
        caption: String::new(),
        created_by: "agent".to_string(),
        created_at: at,
        named_only: false,
    }
}

#[test]
fn a_gallery_is_the_agents_images_newest_first() {
    let mut book = MediaBook::new();
    assert!(book.is_empty());
    for (id, mime, at) in [
        ("one", "image/png", 10),
        ("two", "application/pdf", 20),
        ("three", "image/gif", 30),
        ("four", "image/jpeg", 30),
        ("five", "image/webp", 5),
    ] {
        book.apply(&asset(id, mime, at));
    }
    fn ids(book: &MediaBook, limit: usize) -> Vec<&str> {
        book.images(limit)
            .iter()
            .map(|asset| asset.asset_id.as_str())
            .collect()
    }
    assert_eq!(ids(&book, 500), ["three", "four", "one", "five"]);
    assert_eq!(ids(&book, 2), ["three", "four"]);
    assert_eq!(book.len(), 5);
    assert_eq!(book.get("two").unwrap().mime_type, "application/pdf");
    assert!(book.get("six").is_none());
    // What the log says of a file again takes the place of what it said before.
    book.apply(&asset("one", "image/png", 40));
    assert_eq!(ids(&book, 1), ["one"]);
    assert_eq!(book.len(), 5);
}

#[test]
fn a_file_that_came_along_is_kept_and_is_not_the_agents_own() {
    let mut book = MediaBook::new();
    book.apply(&asset("mine", "image/png", 10));
    let came = Asset {
        named_only: true,
        ..asset("theirs", "image/png", 20)
    };
    book.apply(&came);
    // It is there under its id, for whoever fetches it.
    assert_eq!(book.get("theirs"), Some(&came));
    assert_eq!(book.len(), 2);
    // It is not in the gallery, and nothing of the agent's is made of it.
    let gallery: Vec<&str> = book
        .images(500)
        .iter()
        .map(|asset| asset.asset_id.as_str())
        .collect();
    assert_eq!(gallery, ["mine"]);
    assert!(book.own("theirs").is_none());
    assert!(book.own("mine").is_some());
    // The log says it of the files it is true of, and of no other: what was written
    // before the Host knew of such files reads as the agent's own.
    let written = serde_json::to_value(&came).unwrap();
    assert_eq!(written["named_only"], true);
    let own = serde_json::to_value(asset("mine", "image/png", 10)).unwrap();
    assert!(own.get("named_only").is_none());
    let read: Asset = serde_json::from_value(own).unwrap();
    assert!(!read.named_only);
    // When the agent is found to have published it itself, it is its own from then on.
    book.apply(&asset("theirs", "image/png", 20));
    assert!(book.own("theirs").is_some());
    assert_eq!(book.images(500).len(), 2);
}

#[test]
fn a_published_file_is_written_into_the_log_and_read_back_the_same() {
    let published = asset("asset_x", "image/png", 1_700_000_000_000);
    let written = serde_json::to_vec(&published).unwrap();
    assert_eq!(
        serde_json::from_slice::<Asset>(&written).unwrap(),
        published
    );
    assert_eq!(published.blob(), format!("{}.png", "ab".repeat(32)));
    // An extension in another script is the file's own, and no part of a plain name.
    assert_eq!(blob_name("abc", ".jpég"), "abc");
    assert_eq!(blob_name("abc", ""), "abc");
}

#[test]
fn a_file_that_is_empty_or_too_large_or_of_no_kind_that_is_taken_is_refused() {
    assert_eq!(read(b"", "a.png", "image/png"), Err(Refused::Size));
    assert_eq!(
        read(b"#!/bin/sh\necho\n", "run.sh", "application/x-sh"),
        Err(Refused::Kind)
    );
    let taken = read(b"GIF89a\x02\x00\x03\x00rest", "../My shot.GIF", "").unwrap();
    assert_eq!(
        (
            taken.name.as_str(),
            taken.mime.as_str(),
            taken.extension.as_str()
        ),
        ("My_shot.GIF", "image/gif", ".gif")
    );
    assert_eq!((taken.width, taken.height), (Some(2), Some(3)));
    assert_eq!(Refused::Size.words(), "bad size");
    assert_eq!(Refused::Kind.words(), "unsupported media type");
}

#[test]
fn a_caption_and_a_publisher_are_kept_short() {
    assert_eq!(kept_caption("  A chart \n"), "A chart");
    assert_eq!(kept_caption(&"é".repeat(600)).chars().count(), 500);
    assert_eq!(kept_publisher("  "), "agent");
    assert_eq!(kept_publisher(" oracle "), "oracle");
    assert_eq!(kept_publisher(&"x".repeat(90)).len(), 80);
}

#[test]
fn a_list_shows_as_many_images_as_were_asked_for_within_bounds() {
    for (asked, shown) in [
        (None, 100),
        (Some(""), 100),
        (Some("7"), 7),
        (Some(" 7 "), 7),
        (Some("0"), 100),
        (Some("-3"), 1),
        (Some("501"), 500),
        (Some("many"), 100),
        (Some("1.5"), 100),
    ] {
        assert_eq!(page_size(asked), shown, "{asked:?}");
    }
}
