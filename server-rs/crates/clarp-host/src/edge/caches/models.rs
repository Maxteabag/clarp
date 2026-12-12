//! Persistent disk cache and stale-while-revalidate refresh for `/agent-model-options`.

use super::*;

pub(in crate::edge) const MODEL_OPTIONS_TTL_MS: i64 = 300_000;
/// Bounded wait budget for a cold `/agent-model-options` live CLI probe when no disk cache
/// exists yet. Fast local/test probes complete in ~10-40 ms and return live discovery on the
/// first request; slow external CLIs continue in the background while the HTTP caller receives
/// an immediate file/catalogue baseline and subsequent requests hit RAM in <1 ms.
pub(in crate::edge) const MODEL_OPTIONS_COLD_WAIT: Duration = Duration::from_millis(400);
pub(in crate::edge) const MODEL_OPTIONS_DISK_CACHE_FILE: &str = "model-options-cache.json";
pub(in crate::edge) const MODEL_OPTIONS_DISK_SCHEMA: u32 = 1;

#[derive(Serialize, Deserialize)]
pub(in crate::edge) struct PersistedModelOptions {
    pub(in crate::edge) schema_version: u32,
    pub(in crate::edge) host_contract: u64,
    pub(in crate::edge) deployed_version: String,
    pub(in crate::edge) seats_told: bool,
    pub(in crate::edge) keeps_sign_in: bool,
    pub(in crate::edge) stamps_sig: String,
    pub(in crate::edge) saved_at_ms: i64,
    pub(in crate::edge) body_json: String,
}

pub(in crate::edge) struct ResetModelOptionsRefresh(pub(in crate::edge) Arc<SnapshotCache>);

impl Drop for ResetModelOptionsRefresh {
    fn drop(&mut self) {
        self.0
            .model_options_refreshing
            .store(false, Ordering::Release);
    }
}

pub(in crate::edge) fn model_options_disk_path(app: &App) -> Option<std::path::PathBuf> {
    if std::env::var_os("CLARP_SEALED").is_some_and(|v| !v.is_empty()) {
        return None;
    }
    if app.config.gateway.enabled || app.config.gateway.managed_mode || app.org.generation() > 0 {
        return None;
    }
    let dir = &app.config.data_dir;
    (!dir.as_os_str().is_empty() && dir.is_dir()).then(|| dir.join(MODEL_OPTIONS_DISK_CACHE_FILE))
}

pub(in crate::edge) fn model_options_disk_sig(
    stamps: &[Option<crate::owner::FileStamp>],
) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    struct ByteCounter(usize);
    impl std::fmt::Write for ByteCounter {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0 += s.len();
            Ok(())
        }
    }

    struct DigestWriter<'a>(&'a mut Sha256);
    impl std::fmt::Write for DigestWriter<'_> {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            self.0.update(s.as_bytes());
            Ok(())
        }
    }

    let mut digest = Sha256::new();
    let mut counter = ByteCounter(0);
    let _ = write!(&mut counter, "{stamps:?}");
    digest.update((counter.0 as u64).to_le_bytes());
    let _ = write!(&mut DigestWriter(&mut digest), "{stamps:?}");
    for var in [
        "HOME",
        "PATH",
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CONFIG_FILE",
        "CODEX_HOME",
        "ANTHROPIC_MODEL",
    ] {
        let val = std::env::var(var).unwrap_or_default();
        digest.update((val.len() as u64).to_le_bytes());
        digest.update(val.as_bytes());
    }
    for tool in [
        "claude", "codex", "agy-acp", "grok", "opencode", "deepseek", "muse",
    ] {
        let prog = clarp_backend::program(tool).unwrap_or_default();
        digest.update((prog.len() as u64).to_le_bytes());
        digest.update(prog.as_bytes());
    }
    let finalized = digest.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&finalized[..16]);
    crate::tagged::hex16(&out)
}

pub(in crate::edge) fn write_model_options_disk(
    path: &std::path::Path,
    record: &PersistedModelOptions,
) {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let Some(parent) = path.parent() else {
        return;
    };
    let Ok(payload) = serde_json::to_vec(record) else {
        return;
    };
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".model-options-cache.{}.{seq}.tmp",
        std::process::id()
    ));
    if std::fs::write(&tmp, payload).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub(in crate::edge) fn read_model_options_disk(
    path: &std::path::Path,
    expected_contract: u64,
    expected_version: &str,
    expected_seats: bool,
    expected_keeps_sign_in: bool,
    expected_sig: &str,
) -> Option<(axum::body::Bytes, i64)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > (HOT_ROUTE_CACHE_MAX_BYTES + 8192) as u64 {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    let record: PersistedModelOptions = serde_json::from_slice(&raw).ok()?;
    if record.schema_version != MODEL_OPTIONS_DISK_SCHEMA
        || record.host_contract != expected_contract
        || record.deployed_version != expected_version
        || record.seats_told != expected_seats
        || record.keeps_sign_in != expected_keeps_sign_in
        || record.stamps_sig != expected_sig
        || record.body_json.is_empty()
        || record.body_json.len() > HOT_ROUTE_CACHE_MAX_BYTES
    {
        return None;
    }
    if !serde_json::from_str::<Value>(&record.body_json)
        .ok()
        .is_some_and(|v| v.is_object())
    {
        return None;
    }
    Some((
        axum::body::Bytes::from(record.body_json.into_bytes()),
        record.saved_at_ms,
    ))
}

pub(in crate::edge) fn spawn_persist_model_options_disk(
    app: &App,
    key: &HotRouteKey,
    saved_at_ms: i64,
    bytes: &axum::body::Bytes,
) {
    if key.kind != HotRouteKind::ModelOptions
        || !key.query.is_empty()
        || bytes.len() > HOT_ROUTE_CACHE_MAX_BYTES
    {
        return;
    }
    let Some(path) = model_options_disk_path(app) else {
        return;
    };
    let Ok(body_json) = std::str::from_utf8(bytes) else {
        return;
    };
    let record = PersistedModelOptions {
        schema_version: MODEL_OPTIONS_DISK_SCHEMA,
        host_contract: HOST_CONTRACT,
        deployed_version: app.config.deployed_version.clone(),
        seats_told: key.seats_told,
        keeps_sign_in: crate::logins::sign_in::keeps(app),
        stamps_sig: model_options_disk_sig(&key.stamps),
        saved_at_ms,
        body_json: body_json.to_owned(),
    };
    tokio::task::spawn_blocking(move || write_model_options_disk(&path, &record));
}

/// Deduplicated background stale-while-revalidate refresh for `/agent-model-options` so HTTP
/// callers never block indefinitely waiting on slow external CLI subprocesses.
pub(in crate::edge) fn spawn_model_options_refresh(
    app: App,
    key: HotRouteKey,
    directory: Arc<Directory>,
    availability_quota: Arc<crate::quota::Rows>,
) {
    let _ = spawn_model_options_refresh_notify(app, key, directory, availability_quota);
}

pub(in crate::edge) fn spawn_model_options_refresh_notify(
    app: App,
    key: HotRouteKey,
    directory: Arc<Directory>,
    availability_quota: Arc<crate::quota::Rows>,
) -> Option<tokio::sync::oneshot::Receiver<(Arc<str>, crate::tagged::ExactDigest, axum::body::Bytes)>>
{
    if app
        .snapshot_cache
        .model_options_refreshing
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return None;
    }
    let (notify_tx, notify_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        use axum::body::HttpBody as _;
        use tower::ServiceExt as _;
        let _reset = ResetModelOptionsRefresh(Arc::clone(&app.snapshot_cache));
        let uri = if key.query.is_empty() {
            "/agent-model-options".to_owned()
        } else {
            format!("/agent-model-options?{}", key.query)
        };
        let Ok(req) = Request::builder().uri(&uri).body(axum::body::Body::empty()) else {
            return;
        };
        let Ok(response) = crate::models::routes()
            .with_state(app.clone())
            .oneshot(req)
            .await;
        if response.status() != StatusCode::OK {
            return;
        }
        let Some(size) = response.body().size_hint().exact() else {
            return;
        };
        if size > HOT_ROUTE_CACHE_MAX_BYTES as u64 {
            return;
        }
        let Ok(bytes) = axum::body::to_bytes(response.into_body(), HOT_ROUTE_CACHE_MAX_BYTES).await
        else {
            return;
        };
        let caller = crate::tagged::Caller {
            reader: crate::bound_privacy::Reader::Owner,
            limited: false,
        };
        let raw = crate::tagged::tag_raw(&caller, &bytes);
        let etag: Arc<str> = Arc::from(crate::tagged::hex16(&raw));
        let exact_digest = crate::tagged::ExactDigest(raw);
        let after_limits = app.limits.version();
        let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
        let filled_at_ms = app.clock.now_ms();
        if app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == key.mutation_epoch
            && app.fleet.directory_epoch() == key.directory_epoch
            && app.models.generation() == key.models_generation
        {
            spawn_persist_model_options_disk(&app, &key, filled_at_ms, &bytes);
            store_hot_route(
                &app.snapshot_cache,
                CachedHotRoute {
                    key,
                    limits_version: after_limits,
                    quota_content_epoch,
                    from_disk: false,
                    directory: Arc::downgrade(&directory),
                    availability_quota: Arc::downgrade(&availability_quota),
                    etag: Arc::clone(&etag),
                    exact_digest,
                    body: bytes.clone(),
                    cached_at_ms: filled_at_ms,
                    ttl_ms: MODEL_OPTIONS_TTL_MS,
                },
            );
        }
        let _ = notify_tx.send((etag, exact_digest, bytes));
    });
    Some(notify_rx)
}
