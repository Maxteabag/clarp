use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use clarp_net::ApiClient;

use super::{
    CHUNK, ERROR_GENERIC, ERROR_LOADING_FAILED, ERROR_UNSUPPORTED, PROTOCOL, SLAB_CACHE_MAX_BYTES,
    SLAB_TOTALS_CAP, StreamInfo,
};

/// The Host media a `clarp-media://<n>` stream reads.
pub(super) struct Source {
    pub(super) api: ApiClient,
    pub(super) cache_scope: String,
    pub(super) path: String,
    pub(super) runtime: tokio::runtime::Handle,
}

pub(super) fn sources() -> &'static Mutex<HashMap<u64, Source>> {
    static SOURCES: OnceLock<Mutex<HashMap<u64, Source>>> = OnceLock::new();
    SOURCES.get_or_init(Mutex::default)
}

struct CachedSlab {
    bytes: Arc<Vec<u8>>,
    last_used: u64,
}

/// Bounded LRU cache of aligned `CHUNK`-sized media slabs shared across opens
/// and seeks: keeps head + tail slabs hot for non-faststart MP4 probes,
/// backward scrubs, and instant replays without re-downloading over the wire.
pub(super) struct SlabCache {
    slabs: HashMap<String, HashMap<u64, CachedSlab>>,
    totals: HashMap<String, (u64, u64)>,
    pub(super) total_bytes: usize,
    max_bytes: usize,
    clock: u64,
}

impl SlabCache {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self { slabs: HashMap::new(), totals: HashMap::new(), total_bytes: 0, max_bytes, clock: 0 }
    }

    pub(super) fn get(&mut self, scope: &str, slab: u64) -> Option<(Arc<Vec<u8>>, Option<u64>)> {
        self.clock += 1;
        let now = self.clock;
        let bytes = {
            let entry = self.slabs.get_mut(scope)?.get_mut(&slab)?;
            entry.last_used = now;
            entry.bytes.clone()
        };
        let total = self.totals.get_mut(scope).map(|(t, used)| {
            *used = now;
            *t
        });
        Some((bytes, total))
    }

    pub(super) fn contains(&self, scope: &str, slab: u64) -> bool {
        self.slabs.get(scope).is_some_and(|map| map.contains_key(&slab))
    }

    pub(super) fn insert(&mut self, scope: &str, slab: u64, bytes: Arc<Vec<u8>>, total: Option<u64>) {
        self.clock += 1;
        let now = self.clock;
        if let Some(t) = total {
            self.totals.insert(scope.to_owned(), (t, now));
            while self.totals.len() > SLAB_TOTALS_CAP {
                let oldest = self.totals.iter().min_by_key(|(_, (_, used))| *used).map(|(k, _)| k.clone());
                let Some(key) = oldest else { break };
                self.totals.remove(&key);
            }
        }
        let size = bytes.len();
        if size == 0 || size > self.max_bytes {
            return;
        }
        let map = self.slabs.entry(scope.to_owned()).or_default();
        if let Some(old) = map.insert(slab, CachedSlab { bytes, last_used: now }) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
        }
        self.total_bytes += size;
        while self.total_bytes > self.max_bytes {
            let victim = self
                .slabs
                .iter()
                .flat_map(|(s, m)| m.iter().map(move |(&idx, entry)| (s.as_str(), idx, entry.last_used)))
                .min_by_key(|(_, _, used)| *used)
                .map(|(s, idx, _)| (s.to_owned(), idx));
            let Some((v_scope, v_slab)) = victim else { break };
            let mut empty = false;
            if let Some(map) = self.slabs.get_mut(&v_scope) {
                if let Some(removed) = map.remove(&v_slab) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.bytes.len());
                }
                empty = map.is_empty();
            }
            if empty {
                self.slabs.remove(&v_scope);
            }
        }
    }
}

pub(super) fn slab_cache() -> &'static Mutex<SlabCache> {
    static CACHE: OnceLock<Mutex<SlabCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(SlabCache::new(SLAB_CACHE_MAX_BYTES)))
}

type PrefetchResult = Result<(u64, Arc<Vec<u8>>, Option<u64>), String>;

/// One open stream (mpv's cookie).
pub(super) struct Stream {
    api: ApiClient,
    cache_scope: String,
    path: String,
    runtime: tokio::runtime::Handle,
    position: u64,
    total: Option<u64>,
    /// Current aligned slab bytes, and where they begin in the file.
    buffer: Arc<Vec<u8>>,
    buffer_start: u64,
    cancelled: Arc<AtomicBool>,
    cancel: Arc<tokio::sync::Notify>,
    /// Background sequential prefetch for the next aligned slab `(slab_index, handle)`.
    prefetch: Option<(u64, tokio::task::JoinHandle<PrefetchResult>)>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel.notify_waiters();
        if let Some((_, handle)) = self.prefetch.take() {
            handle.abort();
        }
    }
}

impl Stream {
    pub(super) fn load_slab(&mut self, slab_index: u64) -> Result<(), String> {
        let start = slab_index.saturating_mul(CHUNK);
        if let Some((bytes, total)) = slab_cache().lock().expect("slabs").get(&self.cache_scope, slab_index) {
            if total.is_some() {
                self.total = total;
            }
            self.buffer_start = start;
            self.buffer = bytes;
            return Ok(());
        }
        // If we already kicked off a background prefetch for this exact slab,
        // wait on it instead of issuing a duplicate Range request.
        let matching_prefetch = if self.prefetch.as_ref().is_some_and(|(idx, _)| *idx == slab_index) {
            self.prefetch.take().map(|(_, h)| h)
        } else {
            None
        };
        if let Some(handle) = matching_prefetch {
            let cancel = self.cancel.clone();
            let cancelled = self.cancelled.clone();
            let awaited = self.runtime.block_on(async move {
                let stop = std::pin::pin!(async {
                    while !cancelled.load(Ordering::SeqCst) {
                        cancel.notified().await;
                    }
                });
                match futures_util::future::select(handle, stop).await {
                    futures_util::future::Either::Left((joined, _)) => joined.ok(),
                    futures_util::future::Either::Right((_, handle)) => {
                        handle.abort();
                        Some(Err("cancelled".into()))
                    }
                }
            });
            match awaited {
                Some(Ok((reply_start, bytes, total))) => {
                    if total.is_some() {
                        self.total = total;
                    }
                    self.buffer_start = reply_start;
                    self.buffer = bytes;
                    return Ok(());
                }
                Some(Err(err)) if err == "cancelled" => return Err(err),
                _ => {}
            }
        }
        let api = self.api.clone();
        let path = self.path.clone();
        let cancel = self.cancel.clone();
        let cancelled = self.cancelled.clone();
        let reply = self.runtime.block_on(async move {
            let read = std::pin::pin!(api.media_range(&path, start, CHUNK));
            let stop = std::pin::pin!(async {
                while !cancelled.load(Ordering::SeqCst) {
                    cancel.notified().await;
                }
            });
            match futures_util::future::select(read, stop).await {
                futures_util::future::Either::Left((reply, _)) => reply,
                futures_util::future::Either::Right(_) => Err("cancelled".into()),
            }
        })?;
        if reply.total.is_some() {
            self.total = reply.total;
        }
        let bytes = Arc::new(reply.bytes);
        if !bytes.is_empty() && reply.start == start {
            slab_cache().lock().expect("slabs").insert(&self.cache_scope, slab_index, bytes.clone(), self.total);
        }
        self.buffer_start = reply.start;
        self.buffer = bytes;
        Ok(())
    }

    pub(super) fn maybe_prefetch(&mut self, current_slab: u64) {
        if self.cancelled.load(Ordering::SeqCst) {
            return;
        }
        let next_slab = current_slab.saturating_add(1);
        let next_start = next_slab.saturating_mul(CHUNK);
        if self.total.is_some_and(|t| next_start >= t) {
            return;
        }
        if self.prefetch.as_ref().is_some_and(|(idx, _)| *idx == next_slab) {
            return;
        }
        if slab_cache().lock().expect("slabs").contains(&self.cache_scope, next_slab) {
            return;
        }
        if let Some((_, old)) = self.prefetch.take() {
            old.abort();
        }
        let api = self.api.clone();
        let path = self.path.clone();
        let scope = self.cache_scope.clone();
        let cancel = self.cancel.clone();
        let cancelled = self.cancelled.clone();
        let handle = self.runtime.spawn(async move {
            let read = std::pin::pin!(api.media_range(&path, next_start, CHUNK));
            let stop = std::pin::pin!(async {
                while !cancelled.load(Ordering::SeqCst) {
                    cancel.notified().await;
                }
            });
            let reply = match futures_util::future::select(read, stop).await {
                futures_util::future::Either::Left((reply, _)) => reply,
                futures_util::future::Either::Right(_) => Err("cancelled".into()),
            }?;
            let bytes = Arc::new(reply.bytes);
            if !bytes.is_empty() && reply.start == next_start {
                slab_cache().lock().expect("slabs").insert(&scope, next_slab, bytes.clone(), reply.total);
            }
            Ok((reply.start, bytes, reply.total))
        });
        self.prefetch = Some((next_slab, handle));
    }

    pub(super) fn read(&mut self, out: &mut [u8]) -> Result<usize, String> {
        let end = self.buffer_start + self.buffer.len() as u64;
        if self.position < self.buffer_start || self.position >= end {
            if self.total.is_some_and(|t| self.position >= t) {
                return Ok(0);
            }
            self.load_slab(self.position / CHUNK)?;
        }
        let end = self.buffer_start + self.buffer.len() as u64;
        if self.position < self.buffer_start || self.position >= end {
            return Ok(0);
        }
        let from = (self.position - self.buffer_start) as usize;
        let n = out.len().min(self.buffer.len() - from);
        out[..n].copy_from_slice(&self.buffer[from..from + n]);
        self.position += n as u64;
        if self.position.saturating_sub(self.buffer_start) >= CHUNK / 2 {
            self.maybe_prefetch(self.buffer_start / CHUNK);
        }
        Ok(n)
    }
}

pub(super) unsafe extern "C" fn stream_open(_user: *mut c_void, uri: *mut c_char, info: *mut StreamInfo) -> c_int {
    // SAFETY: mpv passes a NUL-terminated URI and a writable info struct.
    let uri = unsafe { CStr::from_ptr(uri) }.to_string_lossy().into_owned();
    let Some(id) = uri.strip_prefix(&format!("{PROTOCOL}://")).and_then(|n| n.parse::<u64>().ok()) else { return ERROR_LOADING_FAILED };
    let Some((api, cache_scope, path, runtime)) =
        sources().lock().expect("sources").get(&id).map(|s| (s.api.clone(), s.cache_scope.clone(), s.path.clone(), s.runtime.clone()))
    else {
        return ERROR_LOADING_FAILED;
    };
    let mut stream = Box::new(Stream {
        api,
        cache_scope,
        path,
        runtime,
        position: 0,
        total: None,
        buffer: Arc::new(Vec::new()),
        buffer_start: 0,
        cancelled: Arc::default(),
        cancel: Arc::default(),
        prefetch: None,
    });
    // The first slab tells the file's length (and whether it is there), or hits RAM on replay.
    if let Err(error) = stream.load_slab(0) {
        eprintln!("clarp-slint video: couldn't open the media: {error}");
        return ERROR_LOADING_FAILED;
    }
    // SAFETY: as above.
    let info = unsafe { &mut *info };
    info.cookie = Box::into_raw(stream).cast();
    info.read_fn = Some(stream_read);
    info.seek_fn = Some(stream_seek);
    info.size_fn = Some(stream_size);
    info.close_fn = Some(stream_close);
    info.cancel_fn = Some(stream_cancel);
    0
}

unsafe extern "C" fn stream_read(cookie: *mut c_void, buf: *mut c_char, n: u64) -> i64 {
    // SAFETY: the cookie is the Stream stream_open boxed; mpv calls a
    // stream's functions from one thread at a time; buf holds n bytes.
    let stream = unsafe { &mut *cookie.cast::<Stream>() };
    let out = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), n as usize) };
    match stream.read(out) {
        Ok(n) => n as i64,
        Err(error) => {
            if error != "cancelled" {
                eprintln!("clarp-slint video: a read failed: {error}");
            }
            -1
        }
    }
}

unsafe extern "C" fn stream_seek(cookie: *mut c_void, offset: i64) -> i64 {
    // SAFETY: as in stream_read.
    let stream = unsafe { &mut *cookie.cast::<Stream>() };
    if offset < 0 {
        return i64::from(ERROR_GENERIC);
    }
    stream.position = offset as u64;
    offset
}

unsafe extern "C" fn stream_size(cookie: *mut c_void) -> i64 {
    // SAFETY: as in stream_read.
    let stream = unsafe { &*cookie.cast::<Stream>() };
    stream.total.map(|t| t as i64).unwrap_or(i64::from(ERROR_UNSUPPORTED))
}

unsafe extern "C" fn stream_close(cookie: *mut c_void) {
    // SAFETY: the Box stream_open made; mpv closes a stream once.
    drop(unsafe { Box::from_raw(cookie.cast::<Stream>()) });
}

unsafe extern "C" fn stream_cancel(cookie: *mut c_void) {
    // SAFETY: cancel may come from another thread: it touches only the
    // stream's shared flag and notifier.
    let stream = unsafe { &*cookie.cast::<Stream>() };
    stream.cancelled.store(true, Ordering::SeqCst);
    stream.cancel.notify_waiters();
}

