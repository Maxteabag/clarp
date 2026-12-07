use super::*;
use clarp_kernel::gallery::Deletion;
use clarp_kernel::media::Asset;
use clarp_ports::blobs::BlobEngine;
use clarp_ports::kv::KeyValueEngine;
use clarp_store_mem::{MemBlobs, MemKeyValue};

fn image(id: u64, at: i64, digest: &str) -> Image {
    Image::new(
        Asset {
            asset_id: format!("asset_{id:05}"),
            session: "oak".into(),
            source_name: "leaf.png".into(),
            sha256: digest.into(),
            extension: ".png".into(),
            mime_type: "image/png".into(),
            bytes: 5,
            width: Some(1),
            height: Some(1),
            caption: String::new(),
            created_by: "agent".into(),
            created_at: at,
            named_only: false,
        },
        "oak-id".into(),
    )
}

#[test]
fn restart_and_both_republish_orders_leave_the_old_id_gone() {
    for publish_before_release in [false, true] {
        let path = std::path::Path::new("gallery");
        let database = MemKeyValue::new();
        let blobs = MemBlobs::new().open(path).unwrap();
        let open = || Store::open(database.open(path).unwrap(), blobs.clone()).unwrap();
        let mut store = open();
        let old = image(1, 11, "digest");
        let new = image(2, 22, "digest");
        let name = old.asset.blob();
        store.publish(old.clone(), b"image").unwrap();
        store.favorite(&old.asset.asset_id, true, 15).unwrap();
        assert!(store.delete(&old.asset.asset_id, "owner", 18).unwrap().1);
        assert_eq!(blobs.len(&name).unwrap(), Some(5));
        // The store is reopened before the durable removal can be delivered.
        drop(store);
        let mut store = open();
        let check_removed = |store: &Store| {
            assert!(matches!(
                store.read(&old.asset.asset_id, 0, 5),
                Err(Failure::Refused(Refusal::Removed(18)))
            ));
        };
        check_removed(&store);
        if publish_before_release {
            store.publish(new.clone(), b"image").unwrap();
        }
        store.recover(true);
        store.release_due();
        if !publish_before_release {
            assert_eq!(blobs.len(&name).unwrap(), None);
            store.publish(new.clone(), b"image").unwrap();
        }
        assert_eq!(store.read(&new.asset.asset_id, 0, 5).unwrap(), b"image");
        check_removed(&store);
        let (kept, changed) = store.delete(&old.asset.asset_id, "later", 99).unwrap();
        assert!(!changed);
        assert_eq!(
            kept.deletion.unwrap(),
            Deletion {
                at: 18,
                by: "owner".into()
            }
        );
        store.release_due();
        assert_eq!(blobs.len(&name).unwrap(), Some(5));
        store.delete(&new.asset.asset_id, "owner", 100).unwrap();
        store.release_due();
        assert_eq!(blobs.len(&name).unwrap(), None);
    }
}

#[test]
#[ignore = "Measure using tools/build on the build machine"]
fn media_gallery_storage_cost_at_300_and_30000_assets() {
    use std::time::Instant;

    fn measure(count: u64) -> [(u128, u128); 3] {
        let path =
            std::env::temp_dir().join(format!("clarp-gallery-cost-{}-{count}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let db = clarp_store_sqlite::SqliteKeyValue
            .open(&path.join("gallery.db"))
            .unwrap();
        let blobs = clarp_store_files::FileBlobs
            .open(&path.join("blobs"))
            .unwrap();
        let mut store = Store::open(db, blobs).unwrap();
        store.recover(true);
        let halfway = count / 2;
        store
            .import(
                (0..count)
                    .map(|id| {
                        let at = i64::try_from(id).unwrap();
                        let mut row = image(id, at, "shared");
                        if id < halfway {
                            row.deletion = Some(Deletion {
                                at,
                                by: "owner".into(),
                            });
                        }
                        row
                    })
                    .collect(),
            )
            .unwrap();
        let mut samples = [Vec::new(), Vec::new(), Vec::new()];
        for id in 0..100 {
            let stamp = (halfway + (halfway / 2)) as i64;
            let cursor = format!("c{stamp}.asset_{stamp:05}");
            let t = Instant::now();
            let page = store.index.page("oak", false, &cursor, 40).unwrap();
            assert_eq!(std::hint::black_box(page.rows).len(), 40);
            samples[0].push(t.elapsed().as_micros());

            let t = Instant::now();
            let page = store
                .index
                .deleted("oak", (halfway / 2) as i64, 40, count as i64);
            assert_eq!(std::hint::black_box(page.deleted).len(), 40);
            samples[1].push(t.elapsed().as_micros());

            let row = image(count + id, count as i64, &format!("test-{id}"));
            let key = row.asset.asset_id.clone();
            store.publish(row, b"image").unwrap();
            let t = Instant::now();
            assert!(store.delete(&key, "owner", count as i64).unwrap().1);
            store.release_due();
            samples[2].push(t.elapsed().as_micros());
        }
        drop(store);
        std::fs::remove_dir_all(path).unwrap();
        samples.map(|mut times| {
            times.sort_unstable();
            (times[49], times[89])
        })
    }

    let small = measure(300);
    let large = measure(30_000);
    for (name, from, to) in ["gallery page", "tombstones", "delete"]
        .into_iter()
        .zip(small)
        .zip(large)
        .map(|((name, from), to)| (name, from, to))
    {
        eprintln!("media {name}, 300 -> 30000, median and p90 (us): {from:?} -> {to:?}");
        assert!(to.0 <= (from.0 * 2).max(from.0 + 500));
        assert!(to.1 <= (from.1 * 2).max(from.1 + 1000));
    }
}

#[tokio::test]
async fn a_media_request_times_out_and_a_queued_mutation_is_skipped() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let path = std::path::Path::new("gallery-timeout");
    let db = MemKeyValue::new().open(path).unwrap();
    let blobs = MemBlobs::new().open(path).unwrap();
    let writer = Writer::start(Store::open(db, blobs).unwrap()).unwrap();
    let (entered, waiting) = oneshot::channel();
    let (release, blocked) = std::sync::mpsc::sync_channel(1);
    let busy = writer.clone();
    let stalled = tokio::spawn(async move {
        busy.ask(move |_| {
            let _ = entered.send(());
            let _ = blocked.recv_timeout(WAIT * 3);
            Ok(())
        })
        .await
    });
    waiting.await.unwrap();
    let ran = Arc::new(AtomicBool::new(false));
    let marked = ran.clone();
    let refused = writer
        .ask(move |_| {
            marked.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await;
    assert!(matches!(refused, Err(Failure::TimedOut)));
    release.send(()).unwrap();
    let _ = stalled.await.unwrap();
    writer.ask(|_| Ok(())).await.unwrap();
    assert!(!ran.load(Ordering::SeqCst));
}

#[test]
fn stream_target_tracks_mid_stream_tombstones_without_revisiting_the_writer() {
    let path = std::path::Path::new("gallery-stream-target");
    let db = MemKeyValue::new().open(path).unwrap();
    let blobs = MemBlobs::new().open(path).unwrap();
    let mut store = Store::open(db, blobs).unwrap();
    let first = image(1, 10, "shared");
    let second = image(2, 20, "shared");
    store.publish(first.clone(), b"image").unwrap();
    store.publish(second.clone(), b"image").unwrap();

    let target_first = store.stream_target(&first.asset.asset_id).unwrap();
    let target_second = store.stream_target(&second.asset.asset_id).unwrap();
    assert!(
        !target_first
            .tombstones
            .is_removed(&first.asset.asset_id, target_first.generation)
    );
    assert!(
        !target_second
            .tombstones
            .is_removed(&second.asset.asset_id, target_second.generation)
    );

    store.delete(&first.asset.asset_id, "owner", 30).unwrap();
    assert!(
        target_first
            .tombstones
            .is_removed(&first.asset.asset_id, target_first.generation)
    );
    assert!(
        !target_second
            .tombstones
            .is_removed(&second.asset.asset_id, target_second.generation)
    );
    assert_eq!(
        target_second.blobs.read(&target_second.blob, 0, 5).unwrap(),
        b"image"
    );
}

#[tokio::test]
async fn gallery_writer_maintain_truncates_bloated_wal_without_losing_rows() {
    let dir =
        std::env::temp_dir().join(format!("clarp-gallery-wal-maintain-{}", crate::ids::hex(8)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("gallery.db");
    let wal_path = dir.join("gallery.db-wal");

    let db = clarp_store_sqlite::SqliteKeyValue::new()
        .open(&db_path)
        .unwrap();
    let blobs = clarp_store_files::FileBlobs
        .open(&dir.join("blobs"))
        .unwrap();
    let store = Store::open(db, blobs).unwrap();
    let writer = Writer::start(store).unwrap();

    // Publish 30 images with 4 KiB captions (well below WRITES_PER_MAINTAIN=200) so the WAL
    // grows past 100 KiB without triggering automatic maintenance.
    let big_caption = "c".repeat(4000);
    for id in 0..30_u64 {
        let mut row = image(id, i64::try_from(id).unwrap() + 100, &format!("d-{id}"));
        row.asset.caption.clone_from(&big_caption);
        writer
            .ask(move |store| store.publish(row, b"image"))
            .await
            .unwrap();
    }

    let wal_before = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert!(
        wal_before > 64 * 1024,
        "expected gallery.db-wal to grow >64 KiB before maintain(), got {wal_before} bytes"
    );

    writer.maintain().await.unwrap();

    let wal_after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert_eq!(
        wal_after, 0,
        "gallery::Writer::maintain() must truncate gallery.db-wal to 0 bytes"
    );

    let count = writer
        .ask(|store| Ok(store.index.page("oak", false, "", 100).unwrap().rows.len()))
        .await
        .unwrap();
    assert_eq!(count, 30);
    drop(writer);

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let uv: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(uv, 1, "gallery maintenance must never alter user_version");
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}
