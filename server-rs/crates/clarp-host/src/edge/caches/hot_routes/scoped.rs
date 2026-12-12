use super::*;

// Only after the cache key and the privacy guard have been checked. The
// list transfer layer needs the same scope on cache hits as on direct reads.
fn scoped(mut response: Response, caller: crate::tagged::Caller) -> Response {
    response.extensions_mut().insert(caller);
    response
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
        return scoped(cached_snapshot_response(&etag, exact_digest, body), caller);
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
            return scoped(cached_snapshot_response(&etag, exact_digest, body), caller);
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
                caller: caller.clone(),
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
    scoped(cached_snapshot_response(&etag, exact_digest, bytes), caller)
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
        return scoped(response, caller);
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
        return scoped(response, caller);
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
        caller.clone(),
        key,
        hint,
        etag.clone(),
        exact_digest,
        bytes.clone(),
    );
    if header_values_match_etag(&held_etags, &etag) {
        return crate::tagged::not_modified(&etag);
    }
    scoped(
        library::cached_library_response(Some(&etag), exact_digest, bytes),
        caller,
    )
}
