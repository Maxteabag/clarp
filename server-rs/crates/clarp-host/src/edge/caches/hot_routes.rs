//! Hot metadata route caching (`/agent-model-options`, `/harness-providers`, `/backend-usage`)
//! and privacy-scoped post-`bound_privacy` caching for non-owner `/agents/snapshot` and `/artifacts`.

use super::*;

pub(in crate::edge) const HOT_ROUTE_CACHE_MAX: usize = 16;
pub(in crate::edge) const HOT_ROUTE_CACHE_MAX_BYTES: usize = 4 << 20;
pub(in crate::edge) const HOT_ROUTE_CACHE_TOTAL_MAX_BYTES: usize = 4 << 20;
pub(in crate::edge) const HARNESS_PROVIDERS_TTL_MS: i64 = 30_000;
pub(in crate::edge) const BACKEND_USAGE_TTL_MS: i64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::edge) enum HotRouteKind {
    ModelOptions,
    HarnessProviders,
    BackendUsage,
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::edge) struct HotRouteKey {
    pub(in crate::edge) kind: HotRouteKind,
    pub(in crate::edge) query: String,
    pub(in crate::edge) accounts: bool,
    pub(in crate::edge) mutation_epoch: u64,
    pub(in crate::edge) directory_epoch: u64,
    pub(in crate::edge) seats_told: bool,
    pub(in crate::edge) models_generation: u64,
    pub(in crate::edge) usage_epoch: u64,
    pub(in crate::edge) kept_epoch: u64,
    pub(in crate::edge) stamps: Vec<Option<crate::owner::FileStamp>>,
}

pub(in crate::edge) struct CachedHotRoute {
    pub(in crate::edge) key: HotRouteKey,
    pub(in crate::edge) limits_version: u64,
    pub(in crate::edge) quota_content_epoch: u64,
    pub(in crate::edge) from_disk: bool,
    pub(in crate::edge) directory: std::sync::Weak<Directory>,
    pub(in crate::edge) availability_quota: std::sync::Weak<crate::quota::Rows>,
    pub(in crate::edge) etag: Arc<str>,
    pub(in crate::edge) exact_digest: crate::tagged::ExactDigest,
    pub(in crate::edge) body: axum::body::Bytes,
    pub(in crate::edge) cached_at_ms: i64,
    pub(in crate::edge) ttl_ms: i64,
}

pub(in crate::edge) fn tag_ignoring_json_fields(
    caller: &crate::tagged::Caller,
    body: &[u8],
    keys: &[&[u8]],
) -> String {
    use sha2::{Digest as _, Sha256};
    let mut digest = Sha256::new();
    digest.update(if caller.limited {
        b"limited"
    } else {
        b"full\0\0\0"
    });
    digest.update(b"owner\0");
    let mut rest = body;
    while let Some((pos, key_len)) = find_next_json_key(rest, keys) {
        let after_key = pos + key_len;
        digest.update(&rest[..after_key]);
        rest = &rest[after_key..];
        let ws = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let after_ws = &rest[ws..];
        if after_ws.first() == Some(&b'"')
            && let Some(end_quote) = after_ws[1..].iter().position(|&b| b == b'"')
        {
            digest.update(b"\"*\"");
            rest = &after_ws[end_quote + 2..];
            continue;
        }
        let has_minus = after_ws.first() == Some(&b'-');
        let mut num_len = usize::from(has_minus);
        num_len += after_ws[num_len..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if num_len > usize::from(has_minus) {
            digest.update(b"*");
            rest = &after_ws[num_len..];
        }
    }
    if !rest.is_empty() {
        digest.update(rest);
    }
    let finalized = digest.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&finalized[..16]);
    crate::tagged::hex16(&out)
}

pub(in crate::edge) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let limit = haystack.len() - needle.len();
    let mut offset = 0;
    while offset <= limit {
        let rel = haystack[offset..=limit].iter().position(|&b| b == first)?;
        let pos = offset + rel;
        if &haystack[pos..pos + needle.len()] == needle {
            return Some(pos);
        }
        offset = pos + 1;
    }
    None
}

pub(in crate::edge) fn find_next_json_key(bytes: &[u8], keys: &[&[u8]]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for &key in keys {
        if bytes.len() < key.len() {
            continue;
        }
        let limit = best.map_or(bytes.len(), |(pos, _)| (pos + key.len()).min(bytes.len()));
        let haystack = &bytes[..limit];
        if let Some(pos) = find_subslice(haystack, key) {
            best = match best {
                Some((prev, _)) if prev <= pos => best,
                _ => Some((pos, key.len())),
            };
        }
    }
    best
}

pub(in crate::edge) fn has_empty_limit_events(bytes: &[u8]) -> bool {
    find_subslice(bytes, b"\"limit_events\":[]").is_some()
}

/// Bounds `/backend-usage` cache TTL to the earliest strictly-future `resets_at` timestamp in the
/// response so quota window rollovers invalidate on time without ever clamping past resets to 0.
pub(in crate::edge) fn backend_usage_ttl_ms(bytes: &[u8], now_ms: i64) -> i64 {
    const KEY: &[u8] = b"\"resets_at\":";
    let mut ttl = BACKEND_USAGE_TTL_MS;
    let mut rest = bytes;
    while let Some(pos) = find_subslice(rest, KEY) {
        rest = &rest[pos + KEY.len()..];
        let ws = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
        let after_ws = &rest[ws..];
        if after_ws.first() == Some(&b'"')
            && let Some(end) = after_ws[1..].iter().position(|&b| b == b'"')
        {
            if let Ok(text) = std::str::from_utf8(&after_ws[1..1 + end])
                && let Some(reset_ms) = clarp_kernel::quota::from_text(text)
                && reset_ms > now_ms
            {
                ttl = ttl.min(reset_ms.saturating_sub(now_ms));
            }
            rest = &after_ws[end + 2..];
        }
    }
    ttl
}

pub(in crate::edge) fn store_hot_route(cache: &SnapshotCache, entry: CachedHotRoute) {
    let mut entries = cache
        .hot_routes
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    entries.retain(|existing| {
        !(existing.key.kind == entry.key.kind
            && existing.key.query == entry.key.query
            && existing.key.accounts == entry.key.accounts)
    });
    let mut total_bytes: usize = entries.iter().map(|existing| existing.body.len()).sum();
    while entries.len() >= HOT_ROUTE_CACHE_MAX
        || total_bytes.saturating_add(entry.body.len()) > HOT_ROUTE_CACHE_TOTAL_MAX_BYTES
    {
        if entries.is_empty() {
            break;
        }
        let evicted = entries.remove(0);
        total_bytes = total_bytes.saturating_sub(evicted.body.len());
    }
    entries.push(entry);
}

pub(in crate::edge) fn hot_route_stamps(
    app: &App,
    kind: HotRouteKind,
) -> Option<Vec<Option<crate::owner::FileStamp>>> {
    let home = crate::config::home();
    let mut stamps = Vec::with_capacity(12);
    let opencode_auth = home.join(".local/share/opencode/auth.json");
    let opencode_models = home.join(".cache/opencode/models.json");
    let opencode_cfg = home.join(".config/opencode/opencode.json");
    match kind {
        HotRouteKind::ModelOptions => {
            let codex_cfg = crate::past::codex_home(&home).join("config.toml");
            let host_cfg = crate::config::host_config_file();
            push_quota_auth_stamps(&home, &mut stamps)?;
            push_stamp(&mut stamps, Some(&codex_cfg))?;
            push_stamp(&mut stamps, Some(&opencode_auth))?;
            push_stamp(&mut stamps, Some(&opencode_models))?;
            push_stamp(&mut stamps, Some(&opencode_cfg))?;
            push_stamp(&mut stamps, host_cfg.as_deref())?;
            push_stamp(&mut stamps, app.config.speech_keys.as_deref())?;
        }
        HotRouteKind::HarnessProviders => {
            let host_cfg = crate::config::host_config_file();
            push_stamp(&mut stamps, Some(&opencode_auth))?;
            push_stamp(&mut stamps, Some(&opencode_models))?;
            push_stamp(&mut stamps, Some(&opencode_cfg))?;
            push_stamp(&mut stamps, host_cfg.as_deref())?;
        }
        HotRouteKind::BackendUsage => {
            push_stamp(&mut stamps, Some(&opencode_auth))?;
            push_quota_auth_stamps(&home, &mut stamps)?;
        }
    }
    Some(stamps)
}

pub(in crate::edge) fn query_asks_refresh(query: &str) -> bool {
    url::form_urlencoded::parse(query.as_bytes()).any(|(k, v)| {
        k == "refresh" && matches!(v.to_ascii_lowercase().as_str(), "1" | "yes" | "true")
    })
}

pub(in crate::edge) async fn scoped_snapshot_cache(
    app: App,
    principal: Principal,
    request: Request,
    next: Next,
) -> Response {
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let Ok(reader) =
        crate::bound_privacy::reader_of(&app, Some(&principal), request.headers()).await
    else {
        return next.run(request).await;
    };
    if reader == crate::bound_privacy::Reader::Owner {
        return next.run(request).await;
    }
    let caller = crate::tagged::Caller { reader, limited };
    let without_archived = request.uri().query().is_some_and(|query| {
        url::form_urlencoded::parse(query.as_bytes())
            .any(|(k, v)| k == "include_archived" && (v == "0" || v.eq_ignore_ascii_case("false")))
    });
    let held_etags: Vec<HeaderValue> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    if let Some(probe) = snapshot_cache_key(&app, &directory, without_archived, limited).await
        && probe.quota_ready
        && let Some((etag, exact_digest, body)) =
            lookup_scoped_snapshot(&app, &caller, &probe, &directory, now_ms)
    {
        if header_values_match_etag(&held_etags, &etag) {
            return crate::tagged::not_modified(&etag);
        }
        return cached_snapshot_response(&etag, exact_digest, body);
    }
    let _fill = app.snapshot_cache.scoped_snapshot_fill.lock().await;
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    let mut cache_probe = snapshot_cache_key(&app, &directory, without_archived, limited).await;
    if let Some(probe) = &mut cache_probe {
        if !probe.quota_ready {
            let limits_before = app.limits.version();
            let quota = Arc::new(crate::quota::rows(&app).await);
            let limits_after = app.limits.version();
            if let Some(ep) =
                app.snapshot_cache
                    .record_quota_rows(quota, limits_before, limits_after)
            {
                probe.key.quota_epoch = ep;
                probe.quota_ready = true;
            }
        }
        if probe.quota_ready
            && let Some((etag, exact_digest, body)) =
                lookup_scoped_snapshot(&app, &caller, probe, &directory, now_ms)
        {
            if header_values_match_etag(&held_etags, &etag) {
                return crate::tagged::not_modified(&etag);
            }
            return cached_snapshot_response(&etag, exact_digest, body);
        }
    }
    let miss_views_and_alive = cache_probe
        .is_some()
        .then(|| collect_views_and_alive(&directory, now_ms));
    let mut response = next.run(request).await;
    let hint = response.extensions_mut().remove::<SnapshotCacheHint>();
    if response.status() != StatusCode::OK
        || response.headers().contains_key(header::ETAG)
        || response.extensions().get::<crate::tagged::Caller>() != Some(&caller)
    {
        return response;
    }
    let (Some(mut probe), Some((views, alive_hash)), Some(hint)) =
        (cache_probe, miss_views_and_alive, hint)
    else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let hashed = bytes.clone();
    let caller_for_hash = caller.clone();
    let Some((etag, exact_digest)) = crate::packed::run_heavy(move || {
        let raw = crate::tagged::tag_raw(&caller_for_hash, &hashed);
        (
            Arc::<str>::from(crate::tagged::hex16(&raw)),
            crate::tagged::ExactDigest(raw),
        )
    })
    .await
    else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    if hint.ttl_ms > 0
        && let Some(quota_epoch) = hint.quota_epoch
        && Arc::ptr_eq(&hint.directory, &directory)
        && app.limits.version() == hint.limits_after
        && app.fleet.directory_epoch() == probe.key.directory_epoch
        && (!app.config.contact_pictures
            || app.fleet.computer_jobs_epoch() == probe.key.computer_jobs_epoch)
        && (directory.janitors.is_empty()
            || app.fleet.janitors_kept_epoch() == probe.key.janitors_kept_epoch)
    {
        probe.key.quota_epoch = quota_epoch;
        store_scoped_snapshot(
            &app.snapshot_cache,
            ScopedCachedSnapshot {
                caller,
                key: probe.key,
                directory: Arc::downgrade(&directory),
                availability_quota: Arc::downgrade(&probe.availability_quota),
                cartesia_voices: probe.cartesia_voices.as_ref().map(Arc::downgrade),
                views,
                alive_hash,
                etag: Arc::clone(&etag),
                exact_digest,
                body: bytes.clone(),
                cached_at_ms: hint.cached_at_ms,
                ttl_ms: hint.ttl_ms,
            },
        );
    }
    if header_values_match_etag(&held_etags, &etag) {
        return crate::tagged::not_modified(&etag);
    }
    cached_snapshot_response(&etag, exact_digest, bytes)
}

pub(in crate::edge) async fn scoped_artifacts_cache(
    app: App,
    principal: Principal,
    request: Request,
    next: Next,
) -> Response {
    let limited = matches!(
        principal,
        Principal::Device {
            scope: Scope::Limited,
            ..
        }
    );
    let Ok(reader) =
        crate::bound_privacy::reader_of(&app, Some(&principal), request.headers()).await
    else {
        return next.run(request).await;
    };
    if reader == crate::bound_privacy::Reader::Owner {
        return next.run(request).await;
    }
    let query_str = request.uri().query().unwrap_or("");
    let Some(key) = library::parse_artifacts_cache_key(query_str, &app, request.headers(), limited)
    else {
        return next.run(request).await;
    };
    let caller = crate::tagged::Caller { reader, limited };
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    if let Some(response) =
        library::lookup_scoped_artifacts(&app, &caller, &key, &directory, request.headers(), now_ms)
    {
        return response;
    }
    let held_etags: Vec<HeaderValue> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .cloned()
        .collect();
    let _fill = app.library_cache.scoped_artifacts_fill.lock().await;
    let now_ms = app.clock.now_ms();
    let directory = app.fleet.directory();
    if let Some(response) =
        library::lookup_scoped_artifacts(&app, &caller, &key, &directory, request.headers(), now_ms)
    {
        return response;
    }
    let mut response = next.run(request).await;
    let hint = response
        .extensions_mut()
        .remove::<library::ArtifactsCacheHint>();
    if response.status() != StatusCode::OK
        || response.headers().contains_key(header::ETAG)
        || response.extensions().get::<crate::tagged::Caller>() != Some(&caller)
    {
        return response;
    }
    let Some(hint) = hint else {
        return response;
    };
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let hashed = bytes.clone();
    let caller_for_hash = caller.clone();
    let Some((etag, exact_digest)) = crate::packed::run_heavy(move || {
        crate::tagged::tag_and_exact_ignoring_clock(&caller_for_hash, &hashed)
    })
    .await
    else {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    };
    library::store_scoped_artifacts(
        &app,
        caller,
        key,
        hint,
        etag.clone(),
        exact_digest,
        bytes.clone(),
    );
    if header_values_match_etag(&held_etags, &etag) {
        return crate::tagged::not_modified(&etag);
    }
    library::cached_library_response(Some(&etag), exact_digest, bytes)
}

/// Response cache + weak `ETag` `304` + `ExactDigest` layer for expensive, frequently-polled
/// metadata endpoints (`/agent-model-options`, `/harness-providers`, `/backend-usage`), plus
/// privacy-scoped post-`bound_privacy` caching for non-owner `/agents/snapshot` and `/artifacts`.
/// Invalidates immediately on any state mutation, config/auth file change, `Directory` swap,
/// quota/seat update, or turn usage persistence.
pub(in crate::edge) async fn hot_route_cache(
    State(app): State<App>,
    request: Request,
    next: Next,
) -> Response {
    use axum::body::HttpBody as _;
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    if method != Method::GET && method != Method::HEAD {
        // `/send` never alters model options or harness providers; `/backend-usage` tracks turns
        // directly via `usage::epoch()` and `fleet.kept_epoch()`.
        let mutates_hot_state = !matches!(path.as_str(), "/send" | "/chat-read" | "/select")
            && !path.starts_with("/events/");
        if mutates_hot_state {
            app.snapshot_cache
                .mutation_epoch
                .fetch_add(1, Ordering::Release);
        }
        let response = next.run(request).await;
        if mutates_hot_state {
            app.snapshot_cache
                .mutation_epoch
                .fetch_add(1, Ordering::Release);
        }
        return response;
    }
    if method != Method::GET {
        return next.run(request).await;
    }
    if matches!(path.as_str(), "/agents/snapshot" | "/artifacts") {
        let Some(principal) = request.extensions().get::<Principal>().cloned() else {
            return next.run(request).await;
        };
        if is_owner_reader(&principal, request.headers()) {
            return next.run(request).await;
        }
        return if path == "/agents/snapshot" {
            scoped_snapshot_cache(app, principal, request, next).await
        } else {
            scoped_artifacts_cache(app, principal, request, next).await
        };
    }
    let kind = match path.as_str() {
        "/agent-model-options" => HotRouteKind::ModelOptions,
        "/harness-providers" => HotRouteKind::HarnessProviders,
        "/backend-usage" => HotRouteKind::BackendUsage,
        _ => return next.run(request).await,
    };
    let query = request.uri().query().unwrap_or("").to_owned();
    let forced_refresh = kind == HotRouteKind::BackendUsage && query_asks_refresh(&query);
    if forced_refresh {
        app.snapshot_cache
            .hot_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|entry| entry.key.kind != HotRouteKind::BackendUsage);
    }
    let principal = request.extensions().get::<Principal>().cloned();
    let accounts = matches!(
        principal,
        Some(
            Principal::Administrator
                | Principal::Device {
                    scope: Scope::Full,
                    ..
                }
        )
    );
    let transit_running = kind == HotRouteKind::ModelOptions && crate::agent_transit::has_running();
    let stamps = if forced_refresh || transit_running {
        None
    } else {
        hot_route_stamps(&app, kind)
    };
    let directory = app.fleet.directory();
    let availability_quota = Arc::clone(&app.hub.availability_quota.borrow());
    let mutation_epoch = app.snapshot_cache.mutation_epoch.load(Ordering::Acquire);
    let directory_epoch = app.fleet.directory_epoch();
    let usage_epoch = if kind == HotRouteKind::BackendUsage {
        crate::usage::epoch()
    } else {
        0
    };
    let kept_epoch = if kind == HotRouteKind::BackendUsage {
        app.fleet.kept_epoch()
    } else {
        0
    };
    let cache_key = stamps.map(|stamps| HotRouteKey {
        kind,
        query,
        accounts: kind == HotRouteKind::BackendUsage && accounts,
        mutation_epoch,
        directory_epoch,
        seats_told: if kind == HotRouteKind::HarnessProviders {
            false
        } else {
            app.seats.told()
        },
        models_generation: if kind == HotRouteKind::ModelOptions {
            app.models.generation()
        } else {
            0
        },
        usage_epoch,
        kept_epoch,
        stamps,
    });
    enum HotLookup {
        Fresh(Arc<str>, crate::tagged::ExactDigest, axum::body::Bytes),
        StaleModelOptions(Arc<str>, crate::tagged::ExactDigest, axum::body::Bytes),
        Miss,
    }
    let lookup = |key: &HotRouteKey,
                  directory: &Arc<Directory>,
                  availability_quota: &Arc<crate::quota::Rows>,
                  current_limits: u64,
                  now_ms: i64|
     -> HotLookup {
        let entries = app
            .snapshot_cache
            .hot_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stale: Option<(Arc<str>, crate::tagged::ExactDigest, axum::body::Bytes)> = None;
        for entry in entries.iter() {
            if entry.key != *key || !weak_arc_eq(&entry.directory, directory) {
                continue;
            }
            if kind == HotRouteKind::BackendUsage
                && !weak_arc_eq(&entry.availability_quota, availability_quota)
            {
                continue;
            }
            let limits_match = match kind {
                HotRouteKind::HarnessProviders => true,
                HotRouteKind::ModelOptions => {
                    entry.limits_version == current_limits
                        || app
                            .snapshot_cache
                            .quota_matches(current_limits, entry.quota_content_epoch)
                }
                HotRouteKind::BackendUsage => entry.limits_version == current_limits,
            };
            if !limits_match {
                if kind == HotRouteKind::ModelOptions && entry.from_disk && stale.is_none() {
                    stale = Some((
                        Arc::clone(&entry.etag),
                        entry.exact_digest,
                        entry.body.clone(),
                    ));
                }
                continue;
            }
            if now_ms >= entry.cached_at_ms && now_ms - entry.cached_at_ms < entry.ttl_ms {
                return HotLookup::Fresh(
                    Arc::clone(&entry.etag),
                    entry.exact_digest,
                    entry.body.clone(),
                );
            }
            if kind == HotRouteKind::ModelOptions && stale.is_none() {
                stale = Some((
                    Arc::clone(&entry.etag),
                    entry.exact_digest,
                    entry.body.clone(),
                ));
            }
        }
        match stale {
            Some((etag, exact_digest, body)) => {
                HotLookup::StaleModelOptions(etag, exact_digest, body)
            }
            None => HotLookup::Miss,
        }
    };
    if let Some(key) = &cache_key {
        let now_ms = app.clock.now_ms();
        let current_limits = app.limits.version();
        match lookup(key, &directory, &availability_quota, current_limits, now_ms) {
            HotLookup::Fresh(etag, exact_digest, body) => {
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::StaleModelOptions(etag, exact_digest, body) => {
                spawn_model_options_refresh(
                    app.clone(),
                    key.clone(),
                    Arc::clone(&directory),
                    Arc::clone(&availability_quota),
                );
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::Miss => {}
        }
    }
    // Singleflight per hot route kind so concurrent cold callers coalesce instead of stampeding.
    let fill_lock = match kind {
        HotRouteKind::ModelOptions => &app.snapshot_cache.model_options_fill,
        HotRouteKind::HarnessProviders => &app.snapshot_cache.harness_providers_fill,
        HotRouteKind::BackendUsage => &app.snapshot_cache.backend_usage_fill,
    };
    let fill_guard = fill_lock.lock().await;
    if let Some(key) = &cache_key {
        let now_ms = app.clock.now_ms();
        let current_limits = app.limits.version();
        match lookup(key, &directory, &availability_quota, current_limits, now_ms) {
            HotLookup::Fresh(etag, exact_digest, body) => {
                drop(fill_guard);
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::StaleModelOptions(etag, exact_digest, body) => {
                drop(fill_guard);
                spawn_model_options_refresh(
                    app.clone(),
                    key.clone(),
                    Arc::clone(&directory),
                    Arc::clone(&availability_quota),
                );
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, body);
            }
            HotLookup::Miss => {}
        }
        // Cold-boot persistent disk cache for default `/agent-model-options`: serve immediately
        // when all auth/config/env/contract stamps match and revalidate in the background if aged.
        if kind == HotRouteKind::ModelOptions
            && !forced_refresh
            && key.query.is_empty()
            && !app
                .snapshot_cache
                .model_options_disk_loaded
                .swap(true, Ordering::AcqRel)
            && let Some(path) = model_options_disk_path(&app)
        {
            let expected_version = app.config.deployed_version.clone();
            let expected_seats = key.seats_told;
            let expected_keeps_sign_in = crate::logins::sign_in::keeps(&app);
            let expected_sig = model_options_disk_sig(&key.stamps);
            let loaded = crate::packed::run_heavy(move || {
                read_model_options_disk(
                    &path,
                    HOST_CONTRACT,
                    &expected_version,
                    expected_seats,
                    expected_keeps_sign_in,
                    &expected_sig,
                )
            })
            .await
            .flatten();
            if let Some((bytes, saved_at_ms)) = loaded {
                let caller = crate::tagged::Caller {
                    reader: crate::bound_privacy::Reader::Owner,
                    limited: false,
                };
                let raw = crate::tagged::tag_raw(&caller, &bytes);
                let etag: Arc<str> = Arc::from(crate::tagged::hex16(&raw));
                let exact_digest = crate::tagged::ExactDigest(raw);
                let current_limits = app.limits.version();
                let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
                store_hot_route(
                    &app.snapshot_cache,
                    CachedHotRoute {
                        key: key.clone(),
                        limits_version: current_limits,
                        quota_content_epoch,
                        from_disk: true,
                        directory: Arc::downgrade(&directory),
                        availability_quota: Arc::downgrade(&availability_quota),
                        etag: Arc::clone(&etag),
                        exact_digest,
                        body: bytes.clone(),
                        cached_at_ms: saved_at_ms,
                        ttl_ms: MODEL_OPTIONS_TTL_MS,
                    },
                );
                drop(fill_guard);
                let is_fresh = now_ms >= saved_at_ms && now_ms - saved_at_ms < MODEL_OPTIONS_TTL_MS;
                if !is_fresh {
                    spawn_model_options_refresh(
                        app.clone(),
                        key.clone(),
                        Arc::clone(&directory),
                        Arc::clone(&availability_quota),
                    );
                }
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
        }
        // Cold miss with no disk cache yet for default `/agent-model-options`: kick off full live
        // CLI discovery in the background and wait up to `MODEL_OPTIONS_COLD_WAIT`. Fast local/test
        // probes finish well within the window and return live discovery immediately; slow external
        // CLIs continue in the background while we return an immediate baseline catalogue.
        if kind == HotRouteKind::ModelOptions && !forced_refresh && key.query.is_empty() {
            if let Some(rx) = spawn_model_options_refresh_notify(
                app.clone(),
                key.clone(),
                Arc::clone(&directory),
                Arc::clone(&availability_quota),
            ) && let Ok(Ok((etag, exact_digest, bytes))) =
                tokio::time::timeout(MODEL_OPTIONS_COLD_WAIT, rx).await
            {
                drop(fill_guard);
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
            let fallback = crate::models::told_fast_fallback(&app).await;
            if let Ok(serialized) = serde_json::to_vec(&fallback)
                && serialized.len() <= HOT_ROUTE_CACHE_MAX_BYTES
            {
                let bytes = axum::body::Bytes::from(serialized);
                let caller = crate::tagged::Caller {
                    reader: crate::bound_privacy::Reader::Owner,
                    limited: false,
                };
                let raw = crate::tagged::tag_raw(&caller, &bytes);
                let etag: Arc<str> = Arc::from(crate::tagged::hex16(&raw));
                let exact_digest = crate::tagged::ExactDigest(raw);
                let current_limits = app.limits.version();
                let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
                let filled_at_ms = app.clock.now_ms();
                if app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == key.mutation_epoch
                    && app.fleet.directory_epoch() == key.directory_epoch
                    && app.models.generation() == key.models_generation
                {
                    // Store with `ttl_ms: 0` and `from_disk: true` (never persisted to disk) so
                    // follow-up requests hit RAM immediately via `StaleModelOptions` while the
                    // background live probe finishes and replaces this entry with full CLI results.
                    store_hot_route(
                        &app.snapshot_cache,
                        CachedHotRoute {
                            key: key.clone(),
                            limits_version: current_limits,
                            quota_content_epoch,
                            from_disk: true,
                            directory: Arc::downgrade(&directory),
                            availability_quota: Arc::downgrade(&availability_quota),
                            etag: Arc::clone(&etag),
                            exact_digest,
                            body: bytes.clone(),
                            cached_at_ms: filled_at_ms,
                            ttl_ms: 0,
                        },
                    );
                }
                drop(fill_guard);
                if if_none_match_hits(request.headers(), &etag) {
                    return crate::tagged::not_modified(&etag);
                }
                return cached_snapshot_response(&etag, exact_digest, bytes);
            }
        }
    }
    let _fill_guard = fill_guard;
    let held_if_none_match: Vec<String> = request
        .headers()
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
        .collect();
    let response = next.run(request).await;
    if response.status() != StatusCode::OK {
        return response;
    }
    let Some(size) = response.body().size_hint().exact() else {
        return response;
    };
    if size > HOT_ROUTE_CACHE_MAX_BYTES as u64 {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, HOT_ROUTE_CACHE_MAX_BYTES).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    // Never freeze an active OAuth sign-in polling response.
    if kind == HotRouteKind::HarnessProviders
        && find_subslice(&bytes, b"\"status\":\"running\"").is_some()
    {
        return Response::from_parts(parts, axum::body::Body::from(bytes));
    }
    let caller = crate::tagged::Caller {
        reader: crate::bound_privacy::Reader::Owner,
        limited: kind == HotRouteKind::BackendUsage && !accounts,
    };
    let (etag, exact_digest): (Arc<str>, _) = if kind == HotRouteKind::BackendUsage {
        let tag = tag_ignoring_json_fields(&caller, &bytes, &[b"\"observed_at\":"]);
        (Arc::from(tag), crate::tagged::body_exact_digest(&bytes))
    } else {
        let raw = crate::tagged::tag_raw(&caller, &bytes);
        (
            Arc::from(crate::tagged::hex16(&raw)),
            crate::tagged::ExactDigest(raw),
        )
    };
    let filled_at_ms = app.clock.now_ms();
    let after_limits = app.limits.version();
    let quota_content_epoch = app.snapshot_cache.quota_content_epoch();
    if let Some(key) = cache_key {
        let ttl_ms = match kind {
            HotRouteKind::ModelOptions => MODEL_OPTIONS_TTL_MS,
            HotRouteKind::HarnessProviders => HARNESS_PROVIDERS_TTL_MS,
            HotRouteKind::BackendUsage => backend_usage_ttl_ms(&bytes, filled_at_ms),
        };
        let still_clean = ttl_ms > 0
            && app.snapshot_cache.mutation_epoch.load(Ordering::Acquire) == mutation_epoch
            && app.fleet.directory_epoch() == directory_epoch
            && (kind != HotRouteKind::ModelOptions
                || app.models.generation() == key.models_generation)
            && (kind != HotRouteKind::BackendUsage
                || (crate::usage::epoch() == usage_epoch
                    && app.fleet.kept_epoch() == kept_epoch
                    && has_empty_limit_events(&bytes)));
        if still_clean {
            if kind == HotRouteKind::ModelOptions {
                spawn_persist_model_options_disk(&app, &key, filled_at_ms, &bytes);
            }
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
                    ttl_ms,
                },
            );
        }
    }
    if held_if_none_match
        .iter()
        .any(|held| crate::tagged::matches(held, &etag))
    {
        return crate::tagged::not_modified(&etag);
    }
    cached_snapshot_response(&etag, exact_digest, bytes)
}
