//! Clip ownership lookup and HTTP byte-range / growing-stream delivery.

use std::collections::{HashMap, VecDeque};
use std::os::unix::fs::MetadataExt;
use std::path::{Path as FilePath, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use clarp_kernel::media::{self, Part};
use clarp_kernel::said;
use clarp_kernel::spoken::Line;
use futures_util::stream;
use tokio::time::Instant;

use super::preview::preview_not_modified;
use super::{
    AUDIO_IMMUTABLE_CACHE, CHUNK, CLIP_OWNER_CAP, Growing, HERALD_FILE, Made, Progress, WAITS,
    member_by_agent_id,
};
use crate::edge::ApiError;
use crate::fleet::{Directory, Member};

// ---- finding a clip ---------------------------------------------------------------------------

#[derive(Default)]
struct ClipOwners {
    by_clip: HashMap<u64, String>,
    order: VecDeque<u64>,
}

fn clip_owners() -> &'static Mutex<ClipOwners> {
    static OWNERS: OnceLock<Mutex<ClipOwners>> = OnceLock::new();
    OWNERS.get_or_init(|| Mutex::new(ClipOwners::default()))
}

pub(super) fn remember_clip_owner(clip: u64, agent_id: &str) {
    let mut index = clip_owners().lock().unwrap_or_else(PoisonError::into_inner);
    if index
        .by_clip
        .get(&clip)
        .is_some_and(|known| known == agent_id)
    {
        return;
    }
    if index.by_clip.insert(clip, agent_id.to_owned()).is_none() {
        index.order.push_back(clip);
        while index.by_clip.len() > CLIP_OWNER_CAP {
            let Some(oldest) = index.order.pop_front() else {
                break;
            };
            index.by_clip.remove(&oldest);
        }
    }
}

fn clip_owner_hint(clip: u64) -> Option<String> {
    clip_owners()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .by_clip
        .get(&clip)
        .cloned()
}

/// The session of the agent whose speech a clip is; `None` for a clip no agent has (one
/// being made is not yet any agent's line).
pub(crate) fn speaker_of(directory: &Directory, clip: u64) -> Option<String> {
    clip_of(directory, clip).map(|(member, _)| member.record.session.clone())
}

/// The line that became the clip with this number, and whose it is, as the agents' logs
/// have it.
pub(super) fn clip_of(directory: &Directory, clip: u64) -> Option<(Arc<Member>, Line)> {
    if let Some(hint) = clip_owner_hint(clip)
        && let Some(member) = member_by_agent_id(directory, &hint)
        && let Some(line) = member.agent.view().speech.by_clip(clip)
    {
        return Some((member.clone(), line.clone()));
    }
    let found = directory.members.iter().find_map(|member| {
        let view = member.agent.view();
        let line = view.speech.by_clip(clip)?;
        Some((member.clone(), line.clone()))
    });
    if let Some((member, _)) = &found {
        remember_clip_owner(clip, &member.record.agent_id);
    }
    found
}

/// The line whose clip's file has this name, and whose it is.
pub(super) fn clip_named(directory: &Directory, name: &str) -> Option<(Arc<Member>, Line)> {
    let bare = name.strip_prefix(HERALD_FILE).unwrap_or(name);
    if let Some((_, Some(session))) = said::clip_named(bare)
        && let Some(member) = directory.by_session(&session)
        && let Some(line) = member.agent.view().speech.by_file(name)
    {
        return Some((member.clone(), line.clone()));
    }
    directory.members.iter().find_map(|member| {
        let view = member.agent.view();
        let line = view.speech.by_file(name)?;
        Some((member.clone(), line.clone()))
    })
}

// ---- a clip's bytes ---------------------------------------------------------------------------

pub(super) fn plain(status: StatusCode, text: &'static str) -> Response {
    ApiError::plain(status, text).into_response()
}

/// What a file is, by its name.
pub(super) fn kind_of(path: &FilePath) -> &'static str {
    match path.extension().and_then(|end| end.to_str()) {
        Some("mp3") => "audio/mpeg",
        _ => "application/octet-stream",
    }
}

/// Up to `most` bytes from an already-open file starting at `at`, via `pread`.
pub(super) fn read_from_open(file: &std::fs::File, at: u64, most: usize) -> std::io::Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut bytes = vec![0; most.min(CHUNK)];
    let mut filled = 0;
    while filled < bytes.len() {
        match file.read_at(&mut bytes[filled..], at + filled as u64) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    bytes.truncate(filled);
    Ok(bytes)
}

/// A file's bytes from `first` on, `length` of them, read and sent a part at a time.
/// Opens the file once lazily on the blocking pool and reuses its fd via `pread`.
fn file_body(path: PathBuf, first: u64, length: u64) -> Body {
    let opened: Arc<std::sync::OnceLock<std::fs::File>> = Arc::default();
    chunked_body(first, length, move |at, most| {
        let file = match opened.get() {
            Some(file) => file,
            None => {
                let opened_file = std::fs::File::open(&path)?;
                if let Err(extra) = opened.set(opened_file) {
                    drop(extra);
                }
                opened
                    .get()
                    .ok_or_else(|| std::io::Error::other("clip file slot empty"))?
            }
        };
        read_from_open(file, at, most)
    })
}

pub(super) fn chunked_body(
    first: u64,
    length: u64,
    read: impl Fn(u64, usize) -> std::io::Result<Vec<u8>> + Clone + Send + Sync + 'static,
) -> Body {
    let parts = stream::unfold((first, length), move |(at, left)| {
        let read = read.clone();
        async move {
            if left == 0 {
                return None;
            }
            let most = usize::try_from(left).map_or(CHUNK, |left| left.min(CHUNK));
            let read = tokio::task::spawn_blocking(move || read(at, most)).await;
            match read {
                Ok(Ok(part)) if !part.is_empty() => {
                    let sent = part.len() as u64;
                    let rest = (at + sent, left.saturating_sub(sent));
                    Some((Ok(Bytes::from(part)), rest))
                }
                // The file is shorter than it was, or cannot be read: the answer ends short
                // of the length it promised, and the connection ends with it.
                _ => {
                    let short = std::io::Error::other("a clip's file ended early");
                    Some((Err(short), (at, 0)))
                }
            }
        }
    });
    Body::from_stream(parts)
}

/// An answer with these headers. A value that is no header's is left out.
pub(super) fn answer(status: StatusCode, said: Vec<(header::HeaderName, String)>, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    for (name, value) in said {
        if let Ok(value) = HeaderValue::from_str(&value) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

/// Some bytes of a clip's file, or all of them, with what a player needs to know of them.
/// `of` is the whole clip's length as it is told: a number, or `*` while it still grows.
fn part_of_file(path: PathBuf, part: Part, there: u64, of: &str) -> Response {
    part_of(kind_of(&path), part, there, of, |first, length| {
        file_body(path, first, length)
    })
}

pub(super) fn part_of(
    kind: &str,
    part: Part,
    there: u64,
    of: &str,
    body: impl FnOnce(u64, u64) -> Body,
) -> Response {
    let (status, first, length) = match part {
        Part::Whole => (StatusCode::OK, 0, there),
        Part::Bytes { first, last } => (StatusCode::PARTIAL_CONTENT, first, last - first + 1),
        Part::Missing => return no_such_part(of, false),
    };
    let mut said = vec![
        (header::CONTENT_TYPE, kind.to_string()),
        (header::CONTENT_LENGTH, length.to_string()),
        (header::ACCEPT_RANGES, "bytes".to_string()),
    ];
    if status == StatusCode::PARTIAL_CONTENT {
        let last = first + length - 1;
        said.push((header::CONTENT_RANGE, format!("bytes {first}-{last}/{of}")));
    }
    answer(status, said, body(first, length))
}

/// The part that was asked for begins where the clip has no byte. `as_a_file`: answered
/// as the Python Host answers for any file it sends, which says a little more.
pub(super) fn no_such_part(of: &str, as_a_file: bool) -> Response {
    let mut said = vec![
        (header::CONTENT_RANGE, format!("bytes */{of}")),
        (header::CONTENT_LENGTH, "0".to_string()),
    ];
    if as_a_file {
        said.push((header::CONTENT_TYPE, "text/plain".to_string()));
        said.push((header::ACCEPT_RANGES, "bytes".to_string()));
    }
    answer(StatusCode::RANGE_NOT_SATISFIABLE, said, Body::empty())
}

/// Serve a file already opened under a confined directory, using the same
/// range and chunked response as a path-based file.
pub(crate) fn send_open_file(file: std::fs::File, kind: &str, range: &str) -> Response {
    let Ok(found) = file.metadata() else {
        return plain(StatusCode::NOT_FOUND, "not found");
    };
    let total = found.len();
    let part = media::byte_range(range, total);
    if part == Part::Missing {
        return no_such_part(&total.to_string(), true);
    }
    let file = Arc::new(file);
    part_of(kind, part, total, &total.to_string(), |first, length| {
        chunked_body(first, length, move |at, most| {
            read_from_open(&file, at, most)
        })
    })
}

pub(super) fn file_etag(meta: &std::fs::Metadata) -> String {
    format!(
        "{:x}-{:x}-{:x}-{:x}",
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec()
    )
}

enum LoadedFile {
    NotFound,
    StatFailed,
    NotModified(String),
    RangeMissing {
        total: u64,
        as_a_file: bool,
    },
    Inline {
        kind: &'static str,
        part: Part,
        total: u64,
        bytes: Bytes,
        etag: Option<String>,
    },
    Stream {
        kind: &'static str,
        part: Part,
        total: u64,
        file: Arc<std::fs::File>,
        etag: Option<String>,
    },
}

fn finish_loaded_file(loaded: LoadedFile, cache_control: Option<&'static str>) -> Response {
    match loaded {
        LoadedFile::NotFound => plain(StatusCode::NOT_FOUND, "not found"),
        LoadedFile::StatFailed => plain(StatusCode::INTERNAL_SERVER_ERROR, "stat failed"),
        LoadedFile::NotModified(tag) => {
            preview_not_modified(&tag, cache_control.unwrap_or(AUDIO_IMMUTABLE_CACHE))
        }
        LoadedFile::RangeMissing { total, as_a_file } => {
            no_such_part(&total.to_string(), as_a_file)
        }
        LoadedFile::Inline {
            kind,
            part,
            total,
            bytes,
            etag,
        } => {
            let mut response = part_of(kind, part, total, &total.to_string(), |_, _| {
                Body::from(bytes)
            });
            attach_cache_headers(&mut response, etag.as_deref(), cache_control);
            response
        }
        LoadedFile::Stream {
            kind,
            part,
            total,
            file,
            etag,
        } => {
            let mut response = part_of(kind, part, total, &total.to_string(), |first, length| {
                chunked_body(first, length, move |at, most| {
                    read_from_open(&file, at, most)
                })
            });
            attach_cache_headers(&mut response, etag.as_deref(), cache_control);
            response
        }
    }
}

pub(super) fn attach_cache_headers(
    response: &mut Response,
    etag: Option<&str>,
    cache_control: Option<&'static str>,
) {
    if let Some(tag) = etag
        && let Ok(value) = HeaderValue::from_str(&format!("\"{tag}\""))
    {
        response.headers_mut().insert(header::ETAG, value);
    }
    if let Some(cc) = cache_control {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(cc));
    }
}

pub(super) async fn send_file_async(
    path: PathBuf,
    range: String,
    headers: Option<&HeaderMap>,
    cache_control: Option<&'static str>,
) -> Response {
    let if_none_match: Vec<String> = if range.is_empty() && cache_control.is_some() {
        headers
            .into_iter()
            .flat_map(|h| h.get_all(header::IF_NONE_MATCH).iter())
            .filter_map(|v| v.to_str().ok().map(str::to_owned))
            .collect()
    } else {
        Vec::new()
    };
    let with_etag = cache_control.is_some();
    let loaded = tokio::task::spawn_blocking(move || {
        let meta = match std::fs::symlink_metadata(&path) {
            Ok(found) if found.is_file() => found,
            _ => return LoadedFile::NotFound,
        };
        let total = meta.len();
        let etag = with_etag.then(|| file_etag(&meta));
        if let Some(tag) = &etag
            && if_none_match
                .iter()
                .any(|held| crate::tagged::matches(held, tag))
        {
            return LoadedFile::NotModified(tag.clone());
        }
        let part = media::byte_range(&range, total);
        let (first, length) = match part {
            Part::Missing => {
                return LoadedFile::RangeMissing {
                    total,
                    as_a_file: true,
                };
            }
            Part::Whole => (0, total),
            Part::Bytes { first, last } => (first, last - first + 1),
        };
        let kind = kind_of(&path);
        let Ok(file) = std::fs::File::open(&path) else {
            return LoadedFile::NotFound;
        };
        if length <= CHUNK as u64
            && let Ok(len) = usize::try_from(length)
            && let Ok(bytes) = read_from_open(&file, first, len)
            && bytes.len() == len
        {
            return LoadedFile::Inline {
                kind,
                part,
                total,
                bytes: Bytes::from(bytes),
                etag,
            };
        }
        LoadedFile::Stream {
            kind,
            part,
            total,
            file: Arc::new(file),
            etag,
        }
    })
    .await
    .unwrap_or(LoadedFile::StatFailed);
    finish_loaded_file(loaded, cache_control)
}

pub(super) fn send_clip_bytes(bytes: Bytes, range: Option<(u64, Option<u64>)>) -> Response {
    let total = bytes.len() as u64;
    let part = said::clip_part(range, total);
    part_of(
        "audio/mpeg",
        part,
        total,
        &total.to_string(),
        |first, length| {
            let start = usize::try_from(first).unwrap_or(0);
            let end = start
                .saturating_add(usize::try_from(length).unwrap_or(0))
                .min(bytes.len());
            Body::from(bytes.slice(start..end))
        },
    )
}

pub(super) fn no_such_clip_response() -> Response {
    let said = vec![
        (header::CONTENT_TYPE, "text/plain".to_string()),
        (header::CONNECTION, "close".to_string()),
    ];
    answer(StatusCode::NOT_FOUND, said, Body::from("no such clip"))
}

/// A clip that is whole, as the Python Host serves one by its number: all of it, or the
/// part a player asks for, read the way that Host reads it for a clip.
pub(super) async fn send_clip_async(path: PathBuf, range: Option<(u64, Option<u64>)>) -> Response {
    let loaded = tokio::task::spawn_blocking(move || {
        let found = match std::fs::metadata(&path) {
            Ok(found) if found.is_file() => found,
            _ => return LoadedFile::NotFound,
        };
        let total = found.len();
        let part = said::clip_part(range, total);
        let (first, length) = match part {
            Part::Missing => {
                return LoadedFile::RangeMissing {
                    total,
                    as_a_file: false,
                };
            }
            Part::Whole => (0, total),
            Part::Bytes { first, last } => (first, last - first + 1),
        };
        let kind = kind_of(&path);
        let Ok(file) = std::fs::File::open(&path) else {
            return LoadedFile::NotFound;
        };
        if length <= CHUNK as u64
            && let Ok(len) = usize::try_from(length)
            && let Ok(bytes) = read_from_open(&file, first, len)
            && bytes.len() == len
        {
            return LoadedFile::Inline {
                kind,
                part,
                total,
                bytes: Bytes::from(bytes),
                etag: None,
            };
        }
        LoadedFile::Stream {
            kind,
            part,
            total,
            file: Arc::new(file),
            etag: None,
        }
    })
    .await
    .unwrap_or(LoadedFile::StatFailed);
    if matches!(loaded, LoadedFile::NotFound) {
        return no_such_clip_response();
    }
    finish_loaded_file(loaded, None)
}

/// A clip that is being made, from its first byte on, as its bytes come: for a player that
/// takes sound as a stream. It ends when the clip is whole, when no engine will finish it,
/// or when nothing came for too long.
pub(super) fn as_it_grows(growing: Arc<Growing>) -> Response {
    let opened: Arc<OnceLock<std::fs::File>> = Arc::default();
    let heard = growing.progress.subscribe();
    let parts = stream::unfold((0_u64, heard), move |(at, mut heard)| {
        let growing = growing.clone();
        let opened = opened.clone();
        async move {
            let until = Instant::now() + WAITS;
            loop {
                let progress = *heard.borrow_and_update();
                if progress.bytes > at {
                    let left = progress.bytes - at;
                    let most = usize::try_from(left).map_or(CHUNK, |left| left.min(CHUNK));
                    if let Some(part) = growing.read_mem(at, most)
                        && !part.is_empty()
                    {
                        let next = at + part.len() as u64;
                        return Some((Ok::<Bytes, std::io::Error>(part), (next, heard)));
                    }
                    let path = growing.path.clone();
                    let opened = opened.clone();
                    let read = tokio::task::spawn_blocking(move || {
                        let file = match opened.get() {
                            Some(file) => file,
                            None => {
                                let opened_file = std::fs::File::open(&path)?;
                                if let Err(extra) = opened.set(opened_file) {
                                    drop(extra);
                                }
                                opened
                                    .get()
                                    .ok_or_else(|| std::io::Error::other("clip file slot empty"))?
                            }
                        };
                        read_from_open(file, at, most)
                    })
                    .await;
                    return match read {
                        Ok(Ok(part)) if !part.is_empty() => {
                            let next = at + part.len() as u64;
                            Some((
                                Ok::<Bytes, std::io::Error>(Bytes::from(part)),
                                (next, heard),
                            ))
                        }
                        _ => None,
                    };
                }
                if progress.made != Made::Making {
                    return None;
                }
                match tokio::time::timeout_at(until, heard.changed()).await {
                    Ok(Ok(())) => {}
                    _ => return None,
                }
            }
        }
    });
    let said = vec![
        (header::CONTENT_TYPE, "audio/mpeg".to_string()),
        (header::CONNECTION, "close".to_string()),
    ];
    answer(StatusCode::OK, said, Body::from_stream(parts))
}

/// Waits until a clip that is being made has the byte `last`, or is over, or the wait is.
/// Without a `last`, until it is over. Answers how far it has come.
async fn enough(growing: &Growing, last: Option<u64>) -> Progress {
    let mut heard = growing.progress.subscribe();
    let until = Instant::now() + WAITS;
    loop {
        let progress = *heard.borrow_and_update();
        let there = last.is_some_and(|last| progress.bytes > last);
        if there || progress.made != Made::Making {
            return progress;
        }
        match tokio::time::timeout_at(until, heard.changed()).await {
            Ok(Ok(())) => {}
            _ => return growing.now(),
        }
    }
}

/// A part of a clip that is being made, for a player that asks for parts: it is given as
/// far as the clip has come, and told that how long the clip will be is not known yet.
pub(super) async fn part_as_it_grows(growing: Arc<Growing>, range: (u64, Option<u64>)) -> Response {
    let progress = enough(&growing, range.1).await;
    let of = match progress.made {
        Made::Making => "*".to_string(),
        _ => progress.bytes.to_string(),
    };
    match said::clip_part(Some(range), progress.bytes) {
        Part::Missing => no_such_part(&of, false),
        part => {
            let (first, length) = match part {
                Part::Whole => (0, progress.bytes),
                Part::Bytes { first, last } => (first, last - first + 1),
                Part::Missing => unreachable!(),
            };
            if let Ok(len) = usize::try_from(length)
                && let Some(bytes) = growing.read_mem(first, len)
                && bytes.len() == len
            {
                return part_of(kind_of(&growing.path), part, progress.bytes, &of, |_, _| {
                    Body::from(bytes)
                });
            }
            part_of_file(growing.path.clone(), part, progress.bytes, &of)
        }
    }
}
