use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use axum::body::Bytes;
use clarp_ports::blobs::Blobs;

use super::{
    HEAD_SLAB_BYTES, META_CACHE_MAX_ENTRIES, SLAB_CACHE_MAX_BYTES, SLAB_CACHE_MAX_ENTRIES,
    TAIL_SLAB_BYTES,
};
use crate::hub::Hub;

/// Monotonic counter incremented on every gallery deletion so cached asset metadata immediately
/// falls back to the gallery writer and returns exact `410 Gone` responses.
pub(super) static MEDIA_DELETE_EPOCH: AtomicU64 = AtomicU64::new(0);

static MEDIA_READ_CACHE: OnceLock<Mutex<MediaReadCache>> = OnceLock::new();

pub(super) fn media_cache() -> &'static Mutex<MediaReadCache> {
    MEDIA_READ_CACHE.get_or_init(|| Mutex::new(MediaReadCache::default()))
}

pub(super) fn app_scope(hub: &Arc<Hub>) -> usize {
    Arc::as_ptr(hub).addr()
}

/// Invalidates cached metadata for a deleted asset and advances the deletion epoch so any
/// subsequent `GET`/`HEAD` returns `410 Gone` immediately.
pub(crate) fn on_media_deleted(asset_id: &str) {
    MEDIA_DELETE_EPOCH.fetch_add(1, Ordering::Release);
    let mut cache = media_cache().lock().unwrap_or_else(PoisonError::into_inner);
    cache.evict_asset_id(asset_id);
}

#[derive(Clone)]
pub(super) struct CachedAssetMeta {
    pub(super) hub: Weak<Hub>,
    pub(super) blob: String,
    pub(super) mime_type: String,
    pub(super) sha256: String,
    pub(super) total: u64,
    pub(super) blobs: Arc<dyn Blobs>,
    pub(super) tombstones: crate::gallery::Tombstones,
    pub(super) generation: u64,
    pub(super) delete_epoch: u64,
    pub(super) disk_path: Option<PathBuf>,
    pub(super) last_used: u64,
}

pub(super) struct CachedSlabs {
    hub: Weak<Hub>,
    total: u64,
    head: Option<Bytes>,
    tail_offset: u64,
    tail: Option<Bytes>,
    last_used: u64,
}

impl CachedSlabs {
    fn bytes_len(&self) -> usize {
        self.head.as_ref().map_or(0, Bytes::len) + self.tail.as_ref().map_or(0, Bytes::len)
    }

    fn slice(&self, first: u64, length: u64) -> Option<Bytes> {
        if length == 0 {
            return Some(Bytes::new());
        }
        let end = first.checked_add(length)?;
        if let Some(head) = &self.head
            && end <= head.len() as u64
        {
            let start = usize::try_from(first).ok()?;
            let stop = usize::try_from(end).ok()?;
            return Some(head.slice(start..stop));
        }
        if let Some(tail) = &self.tail {
            let tail_end = self.tail_offset.checked_add(tail.len() as u64)?;
            if first >= self.tail_offset && end <= tail_end {
                let start = usize::try_from(first - self.tail_offset).ok()?;
                let stop = usize::try_from(end - self.tail_offset).ok()?;
                return Some(tail.slice(start..stop));
            }
        }
        None
    }
}

#[derive(Default)]
pub(super) struct MediaReadCache {
    tick: u64,
    meta: HashMap<(usize, String), CachedAssetMeta>,
    slabs: HashMap<(usize, String), CachedSlabs>,
    pub(super) slab_bytes: usize,
}

pub(super) struct HeadTailSlabs {
    pub(super) total: u64,
    pub(super) head: Option<Bytes>,
    pub(super) tail_offset: u64,
    pub(super) tail: Option<Bytes>,
}

impl MediaReadCache {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    pub(super) fn get_meta(&mut self, hub: &Arc<Hub>, asset_id: &str) -> Option<CachedAssetMeta> {
        self.get_meta_at_epoch(hub, asset_id, MEDIA_DELETE_EPOCH.load(Ordering::Acquire))
    }

    pub(super) fn get_meta_at_epoch(
        &mut self,
        hub: &Arc<Hub>,
        asset_id: &str,
        current_epoch: u64,
    ) -> Option<CachedAssetMeta> {
        let key = (app_scope(hub), asset_id.to_owned());
        let valid = self.meta.get(&key).is_some_and(|entry| {
            entry.hub.strong_count() > 0
                && entry.hub.as_ptr() == Arc::as_ptr(hub)
                && entry.delete_epoch == current_epoch
                && !entry.tombstones.is_removed(asset_id, entry.generation)
        });
        if !valid {
            self.meta.remove(&key);
            return None;
        }
        let tick = self.next_tick();
        let entry = self.meta.get_mut(&key)?;
        entry.last_used = tick;
        Some(entry.clone())
    }

    pub(super) fn put_meta(&mut self, hub: &Arc<Hub>, asset_id: String, mut entry: CachedAssetMeta) {
        entry.last_used = self.next_tick();
        self.meta.insert((app_scope(hub), asset_id), entry);
        if self.meta.len() > META_CACHE_MAX_ENTRIES {
            self.meta.retain(|_, v| v.hub.strong_count() > 0);
        }
        while self.meta.len() > META_CACHE_MAX_ENTRIES {
            let Some(oldest) = self
                .meta
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.meta.remove(&oldest);
        }
    }

    pub(super) fn evict_meta(&mut self, hub: &Arc<Hub>, asset_id: &str) {
        self.meta.remove(&(app_scope(hub), asset_id.to_owned()));
    }

    pub(super) fn evict_asset_id(&mut self, asset_id: &str) {
        self.meta.retain(|(_, id), _| id != asset_id);
    }

    pub(super) fn get_slice(&mut self, hub: &Arc<Hub>, blob: &str, first: u64, length: u64) -> Option<Bytes> {
        let key = (app_scope(hub), blob.to_owned());
        let alive = self.slabs.get(&key).is_some_and(|entry| {
            entry.hub.strong_count() > 0 && entry.hub.as_ptr() == Arc::as_ptr(hub)
        });
        if !alive {
            if let Some(removed) = self.slabs.remove(&key) {
                self.slab_bytes = self.slab_bytes.saturating_sub(removed.bytes_len());
            }
            return None;
        }
        let tick = self.next_tick();
        let entry = self.slabs.get_mut(&key)?;
        let bytes = entry.slice(first, length)?;
        entry.last_used = tick;
        Some(bytes)
    }

    pub(super) fn get_head_tail(&self, hub: &Arc<Hub>, blob: &str) -> Option<HeadTailSlabs> {
        let key = (app_scope(hub), blob.to_owned());
        let entry = self.slabs.get(&key)?;
        if entry.hub.strong_count() == 0 || entry.hub.as_ptr() != Arc::as_ptr(hub) {
            return None;
        }
        Some(HeadTailSlabs {
            total: entry.total,
            head: entry.head.clone(),
            tail_offset: entry.tail_offset,
            tail: entry.tail.clone(),
        })
    }

    pub(super) fn put_slabs(
        &mut self,
        hub: &Arc<Hub>,
        blob: String,
        total: u64,
        head: Option<Bytes>,
        tail: Option<(u64, Bytes)>,
    ) {
        if head.is_none() && tail.is_none() {
            return;
        }
        let key = (app_scope(hub), blob);
        let tick = self.next_tick();
        let mut entry = match self.slabs.remove(&key) {
            Some(prev)
                if prev.hub.strong_count() > 0
                    && prev.hub.as_ptr() == Arc::as_ptr(hub)
                    && prev.total == total =>
            {
                self.slab_bytes = self.slab_bytes.saturating_sub(prev.bytes_len());
                prev
            }
            Some(prev) => {
                self.slab_bytes = self.slab_bytes.saturating_sub(prev.bytes_len());
                CachedSlabs {
                    hub: Arc::downgrade(hub),
                    total,
                    head: None,
                    tail_offset: 0,
                    tail: None,
                    last_used: tick,
                }
            }
            None => CachedSlabs {
                hub: Arc::downgrade(hub),
                total,
                head: None,
                tail_offset: 0,
                tail: None,
                last_used: tick,
            },
        };
        if let Some(head_bytes) = head
            && head_bytes.len() <= HEAD_SLAB_BYTES
            && entry
                .head
                .as_ref()
                .is_none_or(|old| old.len() < head_bytes.len())
        {
            entry.head = Some(head_bytes);
        }
        if let Some((tail_offset, tail_bytes)) = tail
            && tail_bytes.len() <= TAIL_SLAB_BYTES
            && entry
                .tail
                .as_ref()
                .is_none_or(|old| old.len() < tail_bytes.len())
        {
            entry.tail_offset = tail_offset;
            entry.tail = Some(tail_bytes);
        }
        let added = entry.bytes_len();
        if added == 0 || added > SLAB_CACHE_MAX_BYTES {
            return;
        }
        entry.last_used = tick;
        self.slab_bytes = self.slab_bytes.saturating_add(added);
        self.slabs.insert(key, entry);
        self.evict_slabs_if_needed();
    }

    fn evict_slabs_if_needed(&mut self) {
        if self.slab_bytes <= SLAB_CACHE_MAX_BYTES && self.slabs.len() <= SLAB_CACHE_MAX_ENTRIES {
            return;
        }
        let dead_keys: Vec<_> = self
            .slabs
            .iter()
            .filter(|(_, v)| v.hub.strong_count() == 0)
            .map(|(k, _)| k.clone())
            .collect();
        for key in dead_keys {
            if let Some(removed) = self.slabs.remove(&key) {
                self.slab_bytes = self.slab_bytes.saturating_sub(removed.bytes_len());
            }
        }
        while (self.slab_bytes > SLAB_CACHE_MAX_BYTES || self.slabs.len() > SLAB_CACHE_MAX_ENTRIES)
            && !self.slabs.is_empty()
        {
            let Some(oldest) = self
                .slabs
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.slabs.remove(&oldest) {
                self.slab_bytes = self.slab_bytes.saturating_sub(removed.bytes_len());
            }
        }
    }
}

pub(super) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

pub(super) fn warm_published_slabs(hub: &Arc<Hub>, blob_name: String, blob: &Bytes) {
    let total = blob.len() as u64;
    if total == 0 {
        return;
    }
    // Copy bounded slices for large payloads so `Bytes::slice` never pins a multi-megabyte upload.
    let (head, tail) = if blob.len() <= HEAD_SLAB_BYTES {
        (Some(blob.clone()), None)
    } else {
        let head = Bytes::copy_from_slice(&blob[..HEAD_SLAB_BYTES]);
        let tail_start = blob.len().saturating_sub(TAIL_SLAB_BYTES);
        let tail = Bytes::copy_from_slice(&blob[tail_start..]);
        (Some(head), Some((tail_start as u64, tail)))
    };
    media_cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .put_slabs(hub, blob_name, total, head, tail);
}

