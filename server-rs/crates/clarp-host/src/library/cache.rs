//! Library selection, inbox cursoring, and per-Host response caches.

use super::*;

pub(super) fn select_artifacts(fleet: &Fleet, listing: &Listing) -> Vec<PreparedArtifact> {
    let needle_owned: String = listing.search.to_lowercase().chars().take(200).collect();
    let needle = needle_owned.as_str();
    let mut found: Vec<(&Arc<Member>, &Arc<View>, &Artifact)> = fleet
        .0
        .iter()
        .flat_map(|(member, view)| {
            view.books
                .artifacts
                .artifacts()
                .filter(move |artifact| {
                    artifact_is_listed(artifact)
                        && (listing.session.is_empty() || artifact.session == listing.session)
                        && (listing.agent_id.is_empty() || artifact.agent_id == listing.agent_id)
                        && (listing.kind.is_empty() || artifact.kind == listing.kind)
                        && (needle.is_empty()
                            || artifact.title.to_lowercase().contains(needle)
                            || artifact.summary.to_lowercase().contains(needle))
                        && listing
                            .created_from
                            .is_none_or(|from| artifact.created_at >= from)
                        && listing.created_to.is_none_or(|to| artifact.created_at < to)
                })
                .map(move |artifact| (member, view, artifact))
        })
        .collect();
    let time = |artifact: &Artifact| {
        if listing.by_creation {
            artifact.created_at
        } else {
            artifact.updated_at
        }
    };
    found.sort_by(|(_, _, left), (_, _, right)| {
        time(right)
            .cmp(&time(left))
            .then_with(|| right.artifact_id.cmp(&left.artifact_id))
    });
    let limit = usize::try_from(listing.limit.clamp(1, 500)).unwrap_or(1);
    let offset = usize::try_from(listing.offset.max(0)).unwrap_or(0);
    found
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(member, view, artifact)| PreparedArtifact {
            member: Arc::clone(member),
            view: Arc::clone(view),
            artifact_id: artifact.artifact_id.clone(),
            page_content: None,
            attention_bucket: None,
            hydrated_plan: None,
        })
        .collect()
}

pub(super) fn select_pinned(fleet: &Fleet, limit: i64) -> Vec<PreparedArtifact> {
    let mut found: Vec<(&Arc<Member>, &Arc<View>, &Artifact, i64)> = fleet
        .0
        .iter()
        .flat_map(|(member, view)| {
            view.books
                .artifacts
                .artifacts()
                .filter_map(move |artifact| {
                    let pinned_at = artifact
                        .pinned_at
                        .filter(|_| artifact_is_listed(artifact))?;
                    Some((member, view, artifact, pinned_at))
                })
        })
        .collect();
    found.sort_by(|(_, _, left, left_pin), (_, _, right, right_pin)| {
        right_pin
            .cmp(left_pin)
            .then_with(|| right.artifact_id.cmp(&left.artifact_id))
    });
    found
        .into_iter()
        .take(usize::try_from(limit.clamp(1, 500)).unwrap_or(1))
        .map(|(member, view, artifact, _)| PreparedArtifact {
            member: Arc::clone(member),
            view: Arc::clone(view),
            artifact_id: artifact.artifact_id.clone(),
            page_content: None,
            attention_bucket: None,
            hydrated_plan: None,
        })
        .collect()
}

struct Sha256Writer(Sha256);

impl std::io::Write for Sha256Writer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.update(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct InboxRevisionRow<'a> {
    artifact: &'a Artifact,
    persona: &'a str,
    bucket: &'static str,
}

impl Serialize for InboxRevisionRow<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq as _;
        let mut seq = serializer.serialize_seq(Some(15))?;
        seq.serialize_element(&self.artifact.artifact_id)?;
        seq.serialize_element(&self.artifact.agent_id)?;
        seq.serialize_element(&self.artifact.session)?;
        seq.serialize_element(&self.artifact.kind)?;
        seq.serialize_element(&self.artifact.title)?;
        seq.serialize_element(&self.artifact.summary)?;
        seq.serialize_element(&self.artifact.status)?;
        seq.serialize_element(&self.artifact.reference_id)?;
        seq.serialize_element(&self.artifact.created_at)?;
        seq.serialize_element(&self.artifact.updated_at)?;
        seq.serialize_element(&self.artifact.completed_at)?;
        seq.serialize_element(&self.artifact.archived_at)?;
        seq.serialize_element(&self.artifact.pinned_at)?;
        seq.serialize_element(self.persona)?;
        seq.serialize_element(self.bucket)?;
        seq.end()
    }
}

/// Computes the `/attention/inbox` `snapshot_revision` by streaming canonical JSON directly into
/// SHA-256 without allocating a `Vec<Value>` or intermediate JSON `String`.
pub(super) fn inbox_snapshot_revision(shown: &[(&str, &Artifact, &'static str)]) -> String {
    use std::fmt::Write as _;
    use std::io::Write as _;
    let mut writer = Sha256Writer(Sha256::new());
    let _ = writer.write_all(b"[");
    for (idx, &(persona, artifact, bucket)) in shown.iter().enumerate() {
        if idx > 0 {
            let _ = writer.write_all(b",");
        }
        let _ = serde_json::to_writer(
            &mut writer,
            &InboxRevisionRow {
                artifact,
                persona,
                bucket,
            },
        );
    }
    let _ = writer.write_all(b"]");
    let finalized = writer.0.finalize();
    let mut out = String::with_capacity(finalized.len() * 2);
    for byte in finalized {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

const CURSOR_SIGNS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn encode_inbox_cursor(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let at = |place: usize| u32::from(chunk.get(place).copied().unwrap_or(0));
        let held = (at(0) << 16) | (at(1) << 8) | at(2);
        for (place, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if place <= chunk.len() {
                out.push(char::from(CURSOR_SIGNS[((held >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn decode_inbox_cursor(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut held, mut bits) = (0u32, 0u32);
    for byte in text.trim_end_matches('=').bytes() {
        let six = CURSOR_SIGNS.iter().position(|sign| *sign == byte)?;
        held = (held << 6) | u32::try_from(six).ok()?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((held >> bits) & 0xff).ok()?);
            held &= (1 << bits) - 1;
        }
    }
    Some(out)
}

pub(super) enum InboxCursorError {
    Invalid,
    Stale,
}

fn parse_inbox_cursor(cursor: &str, name: &str) -> Result<usize, InboxCursorError> {
    let said =
        decode_inbox_cursor(cursor).and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    let Some(Value::Object(said)) = said else {
        return Err(InboxCursorError::Invalid);
    };
    let offset = said
        .get("offset")
        .filter(|_| said.len() == 2 && said.contains_key("revision"))
        .and_then(Value::as_u64);
    let Some(offset) = offset else {
        return Err(InboxCursorError::Invalid);
    };
    if said.get("revision").and_then(Value::as_str) != Some(name) {
        return Err(InboxCursorError::Stale);
    }
    Ok(usize::try_from(offset).unwrap_or(usize::MAX))
}

pub(super) struct SelectedInboxPage {
    pub(super) items: Vec<PreparedArtifact>,
    pub(super) next_cursor: Option<String>,
    pub(super) snapshot_revision: String,
    pub(super) total: usize,
}

pub(super) fn select_inbox_page(
    fleet: &Fleet,
    limit: i64,
    cursor: &str,
    now_ms: i64,
) -> Result<SelectedInboxPage, InboxCursorError> {
    let limit = usize::try_from(limit.clamp(1, 200)).unwrap_or(1);
    if cursor.chars().count() > 2048 {
        return Err(InboxCursorError::Invalid);
    }
    let mut shown: Vec<(&Arc<Member>, &Arc<View>, &Artifact, &'static str)> = fleet
        .0
        .iter()
        .flat_map(|(member, view)| {
            view.books
                .artifacts
                .artifacts()
                .filter_map(move |artifact| {
                    Some((member, view, artifact, updates::bucket(artifact, now_ms)?))
                })
        })
        .collect();
    let rank = |bucket: &str| match bucket {
        "blocking" => 0_u8,
        "review" => 1_u8,
        _ => 2_u8,
    };
    shown.sort_by(|(_, _, left, left_b), (_, _, right, right_b)| {
        (rank(left_b), left.created_at)
            .cmp(&(rank(right_b), right.created_at))
            .then_with(|| left.artifact_id.cmp(&right.artifact_id))
    });
    let snapshot_revision = {
        let rev_rows: Vec<(&str, &Artifact, &'static str)> = shown
            .iter()
            .map(|(member, _, artifact, bucket)| {
                (member.record.persona.as_str(), *artifact, *bucket)
            })
            .collect();
        inbox_snapshot_revision(&rev_rows)
    };
    let offset = match cursor {
        "" => 0,
        cursor => parse_inbox_cursor(cursor, &snapshot_revision)?,
    };
    let total = shown.len();
    let items: Vec<PreparedArtifact> = shown
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|(member, view, artifact, bucket)| PreparedArtifact {
            member: Arc::clone(member),
            view: Arc::clone(view),
            artifact_id: artifact.artifact_id.clone(),
            page_content: None,
            attention_bucket: Some(bucket),
            hydrated_plan: None,
        })
        .collect();
    let end = offset.saturating_add(items.len());
    let next_cursor = (end < total).then(|| {
        encode_inbox_cursor(
            format!("{{\"revision\": \"{snapshot_revision}\", \"offset\": {end}}}").as_bytes(),
        )
    });
    Ok(SelectedInboxPage {
        items,
        next_cursor,
        snapshot_revision,
        total,
    })
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ArtifactsCacheKey {
    pub(super) limited: bool,
    pub(super) capable: render_spec::Access,
    pub(super) representation: String,
    pub(super) full: bool,
    pub(super) session: String,
    pub(super) agent_id: String,
    pub(super) kind: String,
    pub(super) search: String,
    pub(super) created_from: Option<i64>,
    pub(super) created_to: Option<i64>,
    pub(super) limit: i64,
    pub(super) offset: i64,
    pub(super) by_creation: bool,
}

#[derive(Clone)]
pub(crate) enum BookWatch {
    All(Vec<Weak<Books>>),
    Scoped(Vec<(usize, bool, Weak<Books>)>),
}

impl BookWatch {
    pub(crate) fn matches(&self, directory: &Directory) -> bool {
        match self {
            Self::All(kept) => books_match(kept, directory),
            Self::Scoped(kept) => kept.iter().all(|(idx, is_janitor, weak)| {
                let member = if *is_janitor {
                    directory.janitors.get(*idx)
                } else {
                    directory.members.get(*idx)
                };
                member.is_some_and(|member| weak_arc_eq(weak, &member.agent.view().books))
            }),
        }
    }
}

/// Metadata passed from non-owner `list_artifacts` through `bound_privacy::guard` so
/// post-privacy responses can be cached per `tagged::Caller` without re-walking `Books`.
#[derive(Clone)]
pub(crate) struct ArtifactsCacheHint {
    pub(crate) books: BookWatch,
    pub(crate) ttl_ms: i64,
    pub(crate) etag_ttl_ms: i64,
    pub(crate) directory: Arc<Directory>,
    pub(crate) cached_at_ms: i64,
}

pub(super) struct CachedArtifactsEntry {
    pub(super) key: ArtifactsCacheKey,
    pub(super) directory: Weak<Directory>,
    pub(super) books: BookWatch,
    pub(super) etag: String,
    pub(super) exact_digest: crate::tagged::ExactDigest,
    pub(super) body: axum::body::Bytes,
    pub(super) cached_at_ms: i64,
    pub(super) ttl_ms: i64,
    pub(super) etag_ttl_ms: i64,
}

pub(super) struct ScopedArtifactsEntry {
    pub(super) caller: crate::tagged::Caller,
    pub(super) key: ArtifactsCacheKey,
    pub(super) directory: Weak<Directory>,
    pub(super) books: BookWatch,
    pub(super) etag: String,
    pub(super) exact_digest: crate::tagged::ExactDigest,
    pub(super) body: axum::body::Bytes,
    pub(super) cached_at_ms: i64,
    pub(super) ttl_ms: i64,
    pub(super) etag_ttl_ms: i64,
}

#[derive(PartialEq, Eq)]
pub(super) struct InboxCacheKey {
    pub(super) limited: bool,
    pub(super) capable: render_spec::Access,
    pub(super) representation: String,
    pub(super) limit: i64,
    pub(super) cursor: String,
}

pub(super) struct CachedInboxEntry {
    pub(super) key: InboxCacheKey,
    pub(super) directory: Weak<Directory>,
    pub(super) books: Vec<Weak<Books>>,
    pub(super) etag: String,
    pub(super) exact_digest: crate::tagged::ExactDigest,
    pub(super) body: axum::body::Bytes,
    pub(super) cached_at_ms: i64,
    pub(super) ttl_ms: i64,
    pub(super) etag_ttl_ms: i64,
}

#[derive(PartialEq, Eq)]
pub(super) struct PinnedCacheKey {
    pub(super) capable: render_spec::Access,
    pub(super) representation: String,
}

pub(super) struct CachedPinnedEntry {
    pub(super) key: PinnedCacheKey,
    pub(super) directory: Weak<Directory>,
    pub(super) books: Vec<Weak<Books>>,
    pub(super) exact_digest: crate::tagged::ExactDigest,
    pub(super) body: axum::body::Bytes,
    pub(super) cached_at_ms: i64,
    pub(super) ttl_ms: i64,
}

pub(super) fn weak_arc_eq<T>(kept: &Weak<T>, live: &Arc<T>) -> bool {
    std::ptr::eq(kept.as_ptr(), Arc::as_ptr(live))
}

pub(super) fn books_match(kept: &[Weak<Books>], directory: &Directory) -> bool {
    if kept.len() != directory.members.len() + directory.janitors.len() {
        return false;
    }
    kept.iter()
        .zip(directory.members.iter().chain(&directory.janitors))
        .all(|(weak, member)| weak_arc_eq(weak, &member.agent.view().books))
}

/// Per-Host cache of pre-serialized `/artifacts`, `/pinned-artifacts`, and `/attention/inbox`
/// responses, keyed by ABA-safe `Weak<Directory>`, per-agent CoW `Weak<Books>` handles, and
/// exact caller privacy scope (`tagged::Caller`) for non-owner readers.
#[derive(Default)]
pub struct LibraryCache {
    pub(super) artifacts: Mutex<Vec<CachedArtifactsEntry>>,
    pub(super) scoped_artifacts: Mutex<Vec<ScopedArtifactsEntry>>,
    pub(super) inbox: Mutex<Vec<CachedInboxEntry>>,
    pub(super) pinned: Mutex<Vec<CachedPinnedEntry>>,
    pub(super) artifacts_fill: tokio::sync::Mutex<()>,
    pub(crate) scoped_artifacts_fill: tokio::sync::Mutex<()>,
}

pub(super) fn evict_bounded_vec<T>(
    entries: &mut Vec<T>,
    max_entries: usize,
    max_total_bytes: usize,
    incoming_bytes: usize,
    body_len: impl Fn(&T) -> usize,
) {
    let mut total_bytes: usize = entries.iter().map(&body_len).sum();
    while entries.len() >= max_entries
        || total_bytes.saturating_add(incoming_bytes) > max_total_bytes
    {
        if entries.is_empty() {
            break;
        }
        let evicted = entries.remove(0);
        total_bytes = total_bytes.saturating_sub(body_len(&evicted));
    }
}

pub(super) fn evict_library_vec<T>(
    entries: &mut Vec<T>,
    incoming_bytes: usize,
    body_len: impl Fn(&T) -> usize,
) {
    evict_bounded_vec(
        entries,
        LIBRARY_CACHE_MAX,
        LIBRARY_CACHE_TOTAL_MAX_BYTES,
        incoming_bytes,
        body_len,
    );
}

pub(crate) fn cached_library_response(
    etag: Option<&str>,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json");
    if etag.is_some() {
        builder = builder.header(header::CACHE_CONTROL, crate::tagged::KEEP);
    }
    let mut response = builder
        .body(axum::body::Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    if let Some(tag) = etag
        && let Ok(value) = HeaderValue::from_str(&format!("W/\"{tag}\""))
    {
        response.headers_mut().insert(header::ETAG, value);
    }
    response.extensions_mut().insert(exact_digest);
    response
}

pub(super) fn lookup_owner_artifacts(
    app: &App,
    key: &ArtifactsCacheKey,
    directory: &Arc<Directory>,
    headers: &HeaderMap,
    now_ms: i64,
) -> Option<Response> {
    enum Hit {
        NotModified(String),
        Body(String, crate::tagged::ExactDigest, axum::body::Bytes),
    }
    let hit = {
        let entries = app
            .library_cache
            .artifacts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        entries.iter().find_map(|entry| {
            if entry.key != *key
                || !weak_arc_eq(&entry.directory, directory)
                || !entry.books.matches(directory)
                || now_ms < entry.cached_at_ms
                || now_ms - entry.cached_at_ms >= entry.etag_ttl_ms
            {
                return None;
            }
            if crate::edge::if_none_match_hits(headers, &entry.etag) {
                return Some(Hit::NotModified(entry.etag.clone()));
            }
            if now_ms - entry.cached_at_ms < entry.ttl_ms {
                return Some(Hit::Body(
                    entry.etag.clone(),
                    entry.exact_digest,
                    entry.body.clone(),
                ));
            }
            None
        })
    };
    match hit? {
        Hit::NotModified(etag) => Some(crate::tagged::not_modified(&etag)),
        Hit::Body(etag, exact_digest, body) => {
            Some(cached_library_response(Some(&etag), exact_digest, body))
        }
    }
}

pub(crate) fn parse_artifacts_cache_key(
    query_str: &str,
    app: &App,
    headers: &HeaderMap,
    limited: bool,
) -> Option<ArtifactsCacheKey> {
    let query: std::collections::HashMap<String, String> =
        url::form_urlencoded::parse(query_str.as_bytes())
            .into_owned()
            .collect();
    let repr = representation(&query).ok()?.to_owned();
    let full = query.get("full").is_some_and(|v| {
        let trimmed = v.trim();
        trimmed == "1" || trimmed.eq_ignore_ascii_case("true")
    });
    let text = |key: &str| query.get(key).map_or("", |value| value.trim()).to_string();
    let number = |key: &str, otherwise: Option<i64>| match query.get(key).map(String::as_str) {
        None | Some("") => Some(otherwise),
        Some(given) => given.trim().parse::<i64>().ok().map(Some),
    };
    let created_from = number("created_from", None)?;
    let created_to = number("created_to", None)?;
    let limit = number("limit", Some(100))?.unwrap_or(100);
    let offset = number("offset", Some(0))?.unwrap_or(0);
    Some(ArtifactsCacheKey {
        limited,
        capable: render_spec::capable(app, headers),
        representation: repr,
        full,
        session: text("session"),
        agent_id: text("agent_id"),
        kind: text("type"),
        search: text("search"),
        created_from,
        created_to,
        limit,
        offset,
        by_creation: text("order") == "created",
    })
}

pub(crate) fn lookup_scoped_artifacts(
    app: &App,
    caller: &crate::tagged::Caller,
    key: &ArtifactsCacheKey,
    directory: &Arc<Directory>,
    headers: &HeaderMap,
    now_ms: i64,
) -> Option<Response> {
    enum Hit {
        NotModified(String),
        Body(String, crate::tagged::ExactDigest, axum::body::Bytes),
    }
    let hit = {
        let entries = app
            .library_cache
            .scoped_artifacts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        entries.iter().find_map(|entry| {
            if entry.caller != *caller
                || entry.key != *key
                || !weak_arc_eq(&entry.directory, directory)
                || !entry.books.matches(directory)
                || now_ms < entry.cached_at_ms
                || now_ms - entry.cached_at_ms >= entry.etag_ttl_ms
            {
                return None;
            }
            if crate::edge::if_none_match_hits(headers, &entry.etag) {
                return Some(Hit::NotModified(entry.etag.clone()));
            }
            if now_ms - entry.cached_at_ms < entry.ttl_ms {
                return Some(Hit::Body(
                    entry.etag.clone(),
                    entry.exact_digest,
                    entry.body.clone(),
                ));
            }
            None
        })
    };
    match hit? {
        Hit::NotModified(etag) => Some(crate::tagged::not_modified(&etag)),
        Hit::Body(etag, exact_digest, body) => {
            Some(cached_library_response(Some(&etag), exact_digest, body))
        }
    }
}

pub(crate) fn store_scoped_artifacts(
    app: &App,
    caller: crate::tagged::Caller,
    key: ArtifactsCacheKey,
    hint: ArtifactsCacheHint,
    etag: String,
    exact_digest: crate::tagged::ExactDigest,
    body: axum::body::Bytes,
) {
    if hint.etag_ttl_ms <= 0
        || body.len() > SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES
        || !Arc::ptr_eq(&app.fleet.directory(), &hint.directory)
        || !hint.books.matches(&hint.directory)
    {
        return;
    }
    let mut entries = app
        .library_cache
        .scoped_artifacts
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    entries.retain(|entry| !(entry.caller == caller && entry.key == key));
    evict_bounded_vec(
        &mut entries,
        SCOPED_LIBRARY_CACHE_MAX,
        SCOPED_LIBRARY_CACHE_TOTAL_MAX_BYTES,
        body.len(),
        |entry| entry.body.len(),
    );
    entries.push(ScopedArtifactsEntry {
        caller,
        key,
        directory: Arc::downgrade(&hint.directory),
        books: hint.books,
        etag,
        exact_digest,
        body,
        cached_at_ms: hint.cached_at_ms,
        ttl_ms: hint.ttl_ms,
        etag_ttl_ms: hint.etag_ttl_ms,
    });
}

