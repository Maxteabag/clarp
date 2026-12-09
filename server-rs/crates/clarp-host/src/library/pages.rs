//! Report page cache, history digest cache, plan hydration, and representation shaping.

use super::actor_ops::kept_page;
use super::wire_rows::LIST_INLINE_CONTENT_LIMIT;
use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PageCacheKey {
    blobs_ptr: usize,
    sha256: String,
    bytes: u64,
}

#[derive(Default)]
struct PageCache {
    entries: HashMap<PageCacheKey, Arc<String>>,
    order: VecDeque<PageCacheKey>,
    total_bytes: usize,
}

const PAGE_CACHE_MAX_ENTRIES: usize = 32;
const PAGE_CACHE_MAX_BYTES: usize = 4 << 20;
const PAGE_CACHE_SINGLE_MAX: usize = 2 << 20;

fn page_cache() -> &'static Mutex<PageCache> {
    static CACHE: OnceLock<Mutex<PageCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PageCache::default()))
}

fn blobs_id(blobs: &Arc<dyn Blobs>) -> usize {
    Arc::as_ptr(blobs) as *const () as usize
}

fn page_cache_key(blobs_ptr: usize, page: &Page) -> PageCacheKey {
    PageCacheKey {
        blobs_ptr,
        sha256: page.sha256.clone(),
        bytes: page.bytes,
    }
}

fn cached_page(blobs_ptr: usize, page: &Page) -> Option<Arc<String>> {
    let key = page_cache_key(blobs_ptr, page);
    let cache = page_cache().lock().unwrap_or_else(PoisonError::into_inner);
    cache.entries.get(&key).cloned()
}

fn store_page(blobs_ptr: usize, page: &Page, content: Arc<String>) {
    let size = content.len();
    if size > PAGE_CACHE_SINGLE_MAX {
        return;
    }
    let key = page_cache_key(blobs_ptr, page);
    let mut cache = page_cache().lock().unwrap_or_else(PoisonError::into_inner);
    if cache.entries.contains_key(&key) {
        return;
    }
    while cache.entries.len() >= PAGE_CACHE_MAX_ENTRIES
        || cache.total_bytes.saturating_add(size) > PAGE_CACHE_MAX_BYTES
    {
        let Some(oldest) = cache.order.pop_front() else {
            break;
        };
        if let Some(removed) = cache.entries.remove(&oldest) {
            cache.total_bytes = cache.total_bytes.saturating_sub(removed.len());
        }
    }
    cache.total_bytes = cache.total_bytes.saturating_add(size);
    cache.order.push_back(key.clone());
    cache.entries.insert(key, content);
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HistoryDigestKey {
    plan_id: String,
    revision: u64,
    updated_at: i64,
    count: usize,
    last_at: String,
}

type HistoryDigestMap = HashMap<HistoryDigestKey, String>;

const HISTORY_DIGEST_CACHE_MAX: usize = 512;

fn history_digest_cache() -> &'static Mutex<HistoryDigestMap> {
    static CACHE: OnceLock<Mutex<HistoryDigestMap>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn history_digest_for(plan_meta: Option<(&str, u64, i64)>, history: &Value) -> String {
    let entries = history.as_array().map_or(&[][..], Vec::as_slice);
    let key = plan_meta
        .filter(|(id, rev, updated)| !id.is_empty() && *rev > 0 && *updated > 0)
        .map(|(plan_id, revision, updated_at)| HistoryDigestKey {
            plan_id: plan_id.to_owned(),
            revision,
            updated_at,
            count: entries.len(),
            last_at: entries
                .last()
                .and_then(|entry| entry.get("at"))
                .map(Value::to_string)
                .unwrap_or_default(),
        });
    if let Some(key) = &key {
        let cache = history_digest_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(digest) = cache.get(key) {
            return digest.clone();
        }
    }
    use std::fmt::Write as _;
    let raw = Sha256::digest(python::canonical(history).as_bytes());
    let mut digest = String::with_capacity(3 + raw.len() * 2);
    digest.push_str("h1:");
    for byte in raw {
        let _ = write!(digest, "{byte:02x}");
    }
    if let Some(key) = key {
        let mut cache = history_digest_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.len() >= HISTORY_DIGEST_CACHE_MAX && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(key, digest.clone());
    }
    digest
}

/// A report's page as it is kept, served from the content-addressed cache or read on a blocking thread.
pub(super) async fn page_of_shared(app: &App, page: &Page) -> Option<Arc<String>> {
    let blobs_ptr = blobs_id(&app.blobs);
    if let Some(cached) = cached_page(blobs_ptr, page) {
        return Some(cached);
    }
    let (blobs, cloned_page) = (app.blobs.clone(), page.clone());
    let read = tokio::task::spawn_blocking(move || kept_page(blobs.as_ref(), &cloned_page)).await;
    let content = Arc::new(read.ok().flatten()?);
    store_page(blobs_ptr, page, Arc::clone(&content));
    Some(content)
}

/// A report's page as it is kept, read on a thread that may wait for the disk.
pub(super) async fn page_of(app: &App, page: &Page) -> Option<String> {
    page_of_shared(app, page).await.map(|s| (*s).clone())
}

/// A row as it is answered: as a representation asks for it, with its report's page put
/// back, or named where a list leaves it out.
pub(crate) async fn shown(
    app: &App,
    mut row: Value,
    representation: &str,
    capable: render_spec::Access,
) -> Value {
    mark_specs(app, std::slice::from_mut(&mut row), capable);
    with_page(app, row, representation).await
}

/// All spec rows of one response use the same fleet view. Release it before page I/O.
pub(super) fn mark_specs(app: &App, rows: &mut [Value], capable: render_spec::Access) {
    if capable == render_spec::Access::default() {
        return;
    }
    let mut fleet = None;
    for row in rows.iter_mut().filter(|row| row["type"] == spec::KIND) {
        let fleet = fleet.get_or_insert_with(|| Fleet::of(app));
        let id = row["artifact_id"].as_str().unwrap_or("");
        if let Some(artifact) = fleet.spec(id)
            && capable.allows(artifact)
        {
            spec::marked(row, artifact);
        }
    }
}

pub(super) async fn with_page(app: &App, mut row: Value, representation: &str) -> Value {
    let page = reports::named_page(&mut row);
    let mut row = represented(row, representation);
    match page {
        Some(page) if representation == "summary-v1" => reports::without_page(&mut row, &page),
        Some(page) => {
            let content = page_of_shared(app, &page).await;
            if content.is_none() {
                eprintln!("clarp-host: the page of a report is not where it is kept");
            }
            reports::with_page(&mut row, content.as_deref().map_or("", String::as_str));
        }
        None => {}
    }
    row
}

/// Rows as they are answered, in their order. Report page misses are deduplicated and batched
/// into one blocking read instead of awaiting disk I/O sequentially per row.
pub(super) async fn all_shown(
    app: &App,
    mut rows: Vec<Value>,
    representation: &str,
    capable: render_spec::Access,
) -> Vec<Value> {
    mark_specs(app, &mut rows, capable);
    fill_pages(app, rows, representation).await
}

pub(super) async fn fill_pages(app: &App, rows: Vec<Value>, representation: &str) -> Vec<Value> {
    let blobs_ptr = blobs_id(&app.blobs);
    let mut answered = Vec::with_capacity(rows.len());
    let mut missing: Vec<(usize, Page)> = Vec::new();
    for mut row in rows {
        let page = reports::named_page(&mut row);
        let mut row = represented(row, representation);
        match page {
            Some(page) if representation == "summary-v1" => reports::without_page(&mut row, &page),
            Some(page) => {
                if let Some(content) = cached_page(blobs_ptr, &page) {
                    reports::with_page(&mut row, &content);
                } else {
                    missing.push((answered.len(), page));
                }
            }
            None => {}
        }
        answered.push(row);
    }
    if !missing.is_empty() {
        // Deduplicate blob reads when multiple rows reference the same report page.
        let mut unique_index: HashMap<(String, u64), usize> = HashMap::new();
        let mut to_read: Vec<Page> = Vec::new();
        let mut row_slot: Vec<(usize, usize)> = Vec::with_capacity(missing.len());
        for (idx, page) in missing {
            let key = (page.sha256.clone(), page.bytes);
            let slot = *unique_index.entry(key).or_insert_with(|| {
                let slot = to_read.len();
                to_read.push(page);
                slot
            });
            row_slot.push((idx, slot));
        }
        let blobs = app.blobs.clone();
        let read_pages = to_read.clone();
        let fetched = crate::packed::run_heavy(move || {
            read_pages
                .into_iter()
                .map(|page| {
                    kept_page(blobs.as_ref(), &page).map(|mut text| {
                        if text.capacity() > text.len() + text.len() / 8 {
                            text.shrink_to_fit();
                        }
                        Arc::new(text)
                    })
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (page, content) in to_read.iter().zip(fetched.iter()) {
            if let Some(shared) = content {
                store_page(blobs_ptr, page, Arc::clone(shared));
            }
        }
        for (idx, slot) in row_slot {
            match fetched.get(slot).and_then(Option::as_ref) {
                Some(shared) => {
                    reports::with_page(&mut answered[idx], shared);
                }
                None => {
                    eprintln!("clarp-host: the page of a report is not where it is kept");
                    reports::with_page(&mut answered[idx], "");
                }
            }
        }
    }
    answered
}

/// A render spec as its agent keeps it, also one that was thrown away.
pub(super) fn spec_of(app: &App, artifact_id: &str) -> Option<Artifact> {
    Fleet::of(app).spec(artifact_id).cloned()
}

pub(super) fn omit_plan_history(plan: &mut Value) {
    let plan_meta = (|| {
        Some((
            plan.get("plan_id")?.as_str()?.to_owned(),
            plan.get("revision")?.as_u64()?,
            plan.get("updated_at")?.as_i64()?,
        ))
    })();
    let goal = plan.get_mut("goal").and_then(Value::as_object_mut);
    if let Some(goal) = goal
        && let Some(history) = goal.remove("history")
    {
        let entries = history.as_array().map_or(&[][..], Vec::as_slice);
        let last_at = entries.last().and_then(|entry| entry.get("at")).cloned();
        let meta_ref = plan_meta
            .as_ref()
            .map(|(id, rev, updated)| (id.as_str(), *rev, *updated));
        let digest = history_digest_for(meta_ref, &history);
        let left_out = json!({
            "reason": "summary",
            "count": entries.len(),
            "last_at": last_at,
            "digest": digest,
        });
        goal.insert("history_omitted".to_string(), left_out);
    }
}

/// The artifact as a representation asks for it: as it is, without the payload its fields
/// were taken from, or also without the bodies a list does not need.
pub(super) fn represented(mut item: Value, representation: &str) -> Value {
    if representation.is_empty() {
        return item;
    }
    if let Some(fields) = item.as_object_mut() {
        fields.remove("payload");
    }
    if representation == "flat-v1" {
        return item;
    }
    // A plan's history is left out of a list: how much there is of it, when the last of it
    // was, and a digest by which an app knows the history it holds is this one.
    if let Some(plan) = item.get_mut("plan") {
        omit_plan_history(plan);
    }
    item
}

pub(super) fn representation(query: &std::collections::HashMap<String, String>) -> Result<&str, ApiError> {
    match query.get("representation").map_or("", String::as_str) {
        known @ ("" | "flat-v1" | "summary-v1") => Ok(known),
        _ => Err(refused(
            StatusCode::BAD_REQUEST,
            "unsupported artifact representation",
        )),
    }
}


/// Lazily hydrates full plan JSON for selected `"plan"` artifacts when the caller explicitly
/// asks for unslimmed output (`full=1` or `representation=flat-v1`). Normal list views
/// (`summary-v1` and default `!full`) never wake dormant agents.
pub(super) async fn hydrate_plans_for_selected(
    items: &mut [PreparedArtifact],
    now_ms: i64,
    representation: &str,
    full: bool,
) {
    if !full && representation != "flat-v1" {
        return;
    }
    for item in items.iter_mut() {
        let Some(ref_id) = item
            .artifact()
            .filter(|artifact| artifact.kind == "plan" && !artifact.reference_id.is_empty())
            .map(|artifact| artifact.reference_id.clone())
        else {
            continue;
        };
        if !item.view.books.goals.plan_needs_hydration(&ref_id) {
            continue;
        }
        if let Ok(Some(plan)) = item.member.agent.goal_get(ref_id, now_ms).await {
            item.hydrated_plan = Some(plan);
        }
    }
}

/// Lazily hydrates `row["plan"]` on a single-artifact or session-scoped full `"plan"` row when
/// its owning agent is parked with a dehydrated `GoalBook`.
pub(super) async fn hydrate_plan_row(app: &App, row: &mut Value) {
    if row["type"] != "plan" {
        return;
    }
    let ref_id = row["reference_id"].as_str().unwrap_or("");
    let agent_id = row["agent_id"].as_str().unwrap_or("");
    if ref_id.is_empty() || agent_id.is_empty() {
        return;
    }
    let member = app.fleet.directory().anyone(agent_id).cloned();
    let Some(member) = member else {
        return;
    };
    if !member.agent.view().books.goals.plan_needs_hydration(ref_id) {
        return;
    }
    if let Ok(Some(plan)) = member
        .agent
        .goal_get(ref_id.to_owned(), app.clock.now_ms())
        .await
    {
        row["plan"] = plan;
    }
}

pub(super) async fn load_pages_for_selected(
    app: &App,
    mut items: Vec<PreparedArtifact>,
    representation: &str,
    full: bool,
) -> Vec<PreparedArtifact> {
    if representation == "summary-v1" {
        return items;
    }
    let blobs_ptr = blobs_id(&app.blobs);
    let mut missing: Vec<(usize, Page)> = Vec::new();
    for (idx, item) in items.iter_mut().enumerate() {
        let Some(page) = item.artifact().and_then(|artifact| artifact.page.as_ref()) else {
            continue;
        };
        if !full && page.bytes > LIST_INLINE_CONTENT_LIMIT as u64 {
            continue;
        }
        if let Some(content) = cached_page(blobs_ptr, page) {
            item.page_content = Some(content);
        } else {
            missing.push((idx, page.clone()));
        }
    }
    if !missing.is_empty() {
        let mut unique_index: HashMap<(String, u64), usize> = HashMap::new();
        let mut to_read: Vec<Page> = Vec::new();
        let mut row_slot: Vec<(usize, usize)> = Vec::with_capacity(missing.len());
        for (idx, page) in missing {
            let key = (page.sha256.clone(), page.bytes);
            let slot = *unique_index.entry(key).or_insert_with(|| {
                let slot = to_read.len();
                to_read.push(page);
                slot
            });
            row_slot.push((idx, slot));
        }
        let blobs = app.blobs.clone();
        let read_pages = to_read.clone();
        let fetched = crate::packed::run_heavy(move || {
            read_pages
                .into_iter()
                .map(|page| {
                    kept_page(blobs.as_ref(), &page).map(|mut text| {
                        if text.capacity() > text.len() + text.len() / 8 {
                            text.shrink_to_fit();
                        }
                        Arc::new(text)
                    })
                })
                .collect::<Vec<_>>()
        })
        .await
        .unwrap_or_default();
        for (page, content) in to_read.iter().zip(fetched.iter()) {
            if let Some(shared) = content {
                store_page(blobs_ptr, page, Arc::clone(shared));
            }
        }
        let empty = Arc::new(String::new());
        for (idx, slot) in row_slot {
            match fetched.get(slot).and_then(Option::as_ref) {
                Some(shared) => {
                    items[idx].page_content = Some(Arc::clone(shared));
                }
                None => {
                    eprintln!("clarp-host: the page of a report is not where it is kept");
                    items[idx].page_content = Some(Arc::clone(&empty));
                }
            }
        }
    }
    items
}
