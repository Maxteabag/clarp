//! In-memory picture cache, async downsampled decoding, and inline chat/lightbox image blocks.

use clarp_engine::{TranscriptImageReply, TranscriptImageRequest};
use slint::Model;

use crate::App;

use super::*;

/// How a message's image is going, by its Host path.
#[derive(Clone)]
enum Picture {
    Loading,
    Loaded {
        image: slint::Image,
        /// Longest-side pixel cap this entry was decoded at.
        max_side: u32,
        /// Whether the source was larger than `max_side` (so opening the
        /// lightbox can upgrade it to `PICTURE_SIDE`).
        downscaled: bool,
        /// Decoded RGBA pixel footprint in bytes for LRU byte-budget eviction.
        bytes: usize,
    },
    /// It could not be fetched or shown. With the Host's live epoch at the
    /// time, it is fetched again once that Host has been live since (it
    /// was out of reach); without one (not an image) never.
    Failed(Option<u64>),
}

impl Picture {
    fn bytes(&self) -> usize {
        match self {
            Picture::Loaded { bytes, .. } => *bytes,
            Picture::Loading | Picture::Failed(_) => 0,
        }
    }
}

/// Host endpoint and image path. Different Hosts may use the same asset id.
type PictureKey = (String, String);

/// Maximum decoded chat pictures kept in memory (bounded by both entry count
/// and total RGBA pixel bytes; in-flight `Picture::Loading` entries are never
/// evicted).
const PICTURES_CAP: usize = 64;
const PICTURES_MAX_BYTES: usize = 32 * 1024 * 1024;

thread_local! {
    static PICTURES: std::cell::RefCell<crate::model_sync::LruCache<PictureKey, Picture>> =
        std::cell::RefCell::new(crate::model_sync::LruCache::new(PICTURES_CAP));
    static PICTURE_REQUESTS: std::cell::RefCell<std::collections::HashMap<PictureKey, (TranscriptImageRequest, Option<u64>, u32)>> = std::cell::RefCell::default();
    /// Bumped whenever a picture lands, so rows with images are drawn again.
    static PICTURES_LANDED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub(super) fn settle_pictures(app: &App) {
    let mut engine = app.engine.borrow_mut();
    // Failed while its Host was out of reach, and that Host has been live
    // since: forgotten, so its rows ask for it again (once per return).
    let retried = PICTURES.with(|pictures| {
        let mut pictures = pictures.borrow_mut();
        let before = pictures.len();
        pictures.retain(|key, picture| match picture {
            Picture::Failed(Some(failed_at)) => engine.live_epoch(&key.0).is_none_or(|now| now == *failed_at),
            _ => true,
        });
        before != pictures.len()
    });
    if retried {
        PICTURES_LANDED.with(|landed| landed.set(landed.get() + 1));
    }
    PICTURE_REQUESTS.with(|requests| requests.borrow_mut().retain(|key, (request, epoch, max_side)| {
        let cap = *max_side;
        match engine.take_transcript_image(request) {
            TranscriptImageReply::Pending => return true,
            TranscriptImageReply::Abandoned => {
                let removed = PICTURES.with(|pictures| {
                    let mut pictures = pictures.borrow_mut();
                    if matches!(pictures.get(key), Some(Picture::Loading)) {
                        pictures.remove(key);
                        true
                    } else {
                        false
                    }
                });
                if removed {
                    PICTURES_LANDED.with(|landed| landed.set(landed.get() + 1));
                }
            }
            TranscriptImageReply::Received(Ok(bytes)) if picture_is_small(&bytes) => {
                let _ = store_picture(key.clone(), picture_pixels_capped(&bytes, cap), cap, None);
            }
            TranscriptImageReply::Received(Ok(bytes)) => decode_picture_later(key.clone(), bytes, cap),
            TranscriptImageReply::Received(Err(error)) => {
                let _ = store_picture(key.clone(), Err(error), cap, *epoch);
            }
        }
        false
    }));
}

/// The longest side a full-screen lightbox picture is kept at, in pixels.
const PICTURE_SIDE: u32 = 2048;

/// Display-sized longest side for inline single chat images (480×270 logical,
/// 2× HiDPI = 960 px) and gallery tiles (150×120 logical, 2.5× = 400 px).
/// Downsampling off the UI thread to actual display pixels cuts 4K gallery RAM
/// by >18× and eliminates software-renderer downscale stalls on the UI thread.
const INLINE_PICTURE_SIDE: u32 = 960;
const GALLERY_TILE_SIDE: u32 = 400;

/// Pictures up to this many pixels (a 1280×800 screenshot) decode on the UI
/// thread: a few milliseconds, and the row is drawn with them.
const SMALL_PICTURE: u64 = 1280 * 800;

fn picture_is_small(bytes: &[u8]) -> bool {
    image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok())
        .is_some_and(|(width, height)| u64::from(width) * u64::from(height) <= SMALL_PICTURE)
}

/// One picture decodes at a time: a 4K one needs ~25 MB while it is made,
/// and six landing together held 300 MB at once.
static DECODING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Decodes a chat picture off the UI thread at `max_side`; it lands in
/// `picture_landed`.
fn decode_picture_later(key: PictureKey, bytes: Vec<u8>, max_side: u32) {
    crate::platform::runtime::handle().spawn_blocking(move || {
        let pixels = {
            let _one = DECODING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let pixels = picture_pixels_capped(&bytes, max_side);
            drop(bytes);
            give_back_freed_memory();
            pixels
        };
        if let Err(error) = slint::invoke_from_event_loop(move || picture_landed(key, pixels, max_side)) {
            eprintln!("clarp-slint: dropped a decoded picture: {error}");
        }
    });
}

/// Returns the decode's freed buffers to the system: glibc keeps freed
/// memory in its arenas, so the RSS stayed at the peak.
pub(crate) fn give_back_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: malloc_trim only releases free heap pages.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Drops decoded video posters and completed chat picture caches when the
/// window is hidden or occluded (in-flight `Picture::Loading` entries stay).
pub(crate) fn trim_caches() {
    POSTERS.with(|posters| posters.borrow_mut().clear());
    PICTURES.with(|pictures| {
        pictures.borrow_mut().retain(|_, picture| matches!(picture, Picture::Loading));
    });
}

/// A picture's pixels, at most `max_side` on its longest side, plus whether
/// the source was downscaled.
fn picture_pixels_capped(
    bytes: &[u8],
    max_side: u32,
) -> Result<(slint::SharedPixelBuffer<slint::Rgba8Pixel>, bool), String> {
    let decoded = image::load_from_memory(bytes).map_err(|e| e.to_string())?;
    let downscaled = decoded.width().max(decoded.height()) > max_side;
    let decoded = if downscaled { decoded.thumbnail(max_side, max_side) } else { decoded };
    let rgba = decoded.into_rgba8();
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(rgba.as_raw(), rgba.width(), rgba.height());
    drop(rgba);
    Ok((buffer, downscaled))
}

/// A picture's pixels, at most `PICTURE_SIDE` on its longest side, made
/// with one copy beyond the decode.
#[cfg(test)]
fn picture_pixels(bytes: &[u8]) -> Result<slint::SharedPixelBuffer<slint::Rgba8Pixel>, String> {
    picture_pixels_capped(bytes, PICTURE_SIDE).map(|(pixels, _)| pixels)
}

/// A picture decoded off the UI thread: stored, and matching panes / lightbox
/// patched in place without rebuilding the sidebar or re-presenting transcripts.
fn picture_landed(
    key: PictureKey,
    pixels: Result<(slint::SharedPixelBuffer<slint::Rgba8Pixel>, bool), String>,
    max_side: u32,
) {
    let (loaded, failed) = store_picture(key.clone(), pixels, max_side, None);
    if let Some(app) = crate::app() {
        app.refresh_picture_panes(&key.0, &key.1, loaded, failed);
    }
}

/// `epoch`: the Host's live epoch when a fetch failed (None when the bytes
/// arrived but are no picture). Returns `(loaded_image, failed)` for in-place
/// pane patching.
fn store_picture(
    key: PictureKey,
    pixels: Result<(slint::SharedPixelBuffer<slint::Rgba8Pixel>, bool), String>,
    max_side: u32,
    epoch: Option<u64>,
) -> (Option<slint::Image>, bool) {
    let (entry, outcome) = match pixels {
        Ok((pixels, downscaled)) => {
            let bytes = pixels.width() as usize * pixels.height() as usize * 4;
            let image = slint::Image::from_rgba8(pixels);
            (
                Some(Picture::Loaded { image: image.clone(), max_side, downscaled, bytes }),
                (Some(image), false),
            )
        }
        Err(error) => {
            eprintln!("clarp-slint: could not show {} at {}: {error}", key.1, key.0);
            (Some(Picture::Failed(epoch)), (None, true))
        }
    };
    let final_outcome = PICTURES.with(|p| {
        let mut cache = p.borrow_mut();
        // Never overwrite an already-loaded higher-resolution picture with a
        // smaller thumbnail or a transient upgrade error.
        if let Some(Picture::Loaded { image, max_side: existing, .. }) = cache.get(&key) {
            match &entry {
                Some(Picture::Loaded { max_side: next, .. }) if *next < *existing => {
                    return (Some(image.clone()), false);
                }
                Some(Picture::Failed(_)) => {
                    return (Some(image.clone()), false);
                }
                _ => {}
            }
        }
        if let Some(picture) = entry {
            cache.insert_with_evict(key.clone(), picture, |pic| !matches!(pic, Picture::Loading));
            cache.evict_to_budget(PICTURES_MAX_BYTES, &key, Picture::bytes, |pic| {
                !matches!(pic, Picture::Loading)
            });
        }
        outcome
    });
    PICTURES_LANDED.with(|l| l.set(l.get() + 1));
    final_outcome
}

/// Whether `reference` on `host` resolves to `path` (for O(1) in-place image
/// patching when a decoded picture lands).
pub(crate) fn matches_media_path(reference: &str, host: &str, path: &str) -> bool {
    media_path(reference, Some(host)).as_deref() == Some(path)
}

/// The chat Host's media path, from a native reference or same-origin URL.
fn media_path(reference: &str, host: Option<&str>) -> Option<String> {
    if let Some(asset) = clarp_core::media::media_asset_id(reference) {
        return Some(format!("/media/{asset}"));
    }
    if reference.starts_with("/media/") {
        return Some(reference.to_owned());
    }
    if reference.starts_with("media/") {
        return Some(format!("/{reference}"));
    }
    let base = clarp_core::endpoint::normalize_base(url::Url::parse(host?).ok()?);
    let url = url::Url::parse(reference).ok()?;
    let root = clarp_core::endpoint::resolve(&base, "/media/")?;
    let asset = url.path().strip_prefix(root.path())?;
    if !clarp_core::endpoint::same_origin(&url, &base) || asset.is_empty() {
        return None;
    }
    let path = format!("/media/{asset}");
    Some(match url.query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    })
}

/// The `![alt](url)` references a paragraph consists of, or None when it
/// holds anything else.
fn image_lines(paragraph: &str) -> Option<Vec<(String, String)>> {
    let mut found = Vec::new();
    for line in paragraph.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let rest = line.strip_prefix("![")?;
        let (alt, rest) = rest.split_once("](")?;
        let url = rest.strip_suffix(')')?;
        if url.contains(char::is_whitespace) {
            return None;
        }
        found.push((alt.to_owned(), url.to_owned()));
    }
    (!found.is_empty()).then_some(found)
}

/// Queues an asynchronous higher-resolution decode for `key` if a larger
/// `max_side` is needed than what is currently in flight.
fn queue_picture_fetch(app: &App, session: &str, key: PictureKey, max_side: u32, insert_loading: bool) {
    let already_pending = PICTURE_REQUESTS.with(|requests| {
        if let Some((_, _, pending_side)) = requests.borrow_mut().get_mut(&key) {
            *pending_side = (*pending_side).max(max_side);
            true
        } else {
            false
        }
    });
    if already_pending {
        return;
    }
    let request = {
        let mut engine = app.engine.borrow_mut();
        let epoch = engine.live_epoch(&key.0);
        engine.fetch_transcript_image(session, &key.0, &key.1).map(|request| (request, epoch, max_side))
    };
    if let Some(request) = request {
        if insert_loading {
            PICTURES.with(|p| {
                p.borrow_mut().insert_with_evict(
                    key.clone(),
                    Picture::Loading,
                    |pic| !matches!(pic, Picture::Loading),
                );
            });
        }
        PICTURE_REQUESTS.with(|f| f.borrow_mut().insert(key, request));
    }
}

/// When the full-screen lightbox opens on a thumbnail that was downscaled for
/// inline/gallery display, upgrades it asynchronously to `PICTURE_SIDE`.
pub(super) fn upgrade_picture_for_lightbox(app: &App, session: &str, host: &str, reference: &str) {
    let Some(path) = media_path(reference, Some(host)) else { return };
    let key = (host.to_owned(), path);
    let needs_upgrade = PICTURES.with(|p| {
        matches!(
            p.borrow_mut().get(&key),
            Some(Picture::Loaded { max_side, downscaled: true, .. }) if *max_side < PICTURE_SIDE
        )
    });
    if needs_upgrade {
        queue_picture_fetch(app, session, key, PICTURE_SIDE, false);
    }
}

/// A message's image (fetched once from the Host, with the app's token).
fn message_image(alt: &str, reference: &str, session: &str, host: Option<&str>, max_side: u32) -> crate::MessageImage {
    let mut image = crate::MessageImage { url: reference.into(), alt: alt.into(), ..crate::MessageImage::default() };
    let Some(path) = media_path(reference, host) else {
        image.failed = true;
        image.foreign = true;
        return image;
    };
    let Some(host) = host else { return image };
    let key = (host.to_owned(), path);
    let state = PICTURES.with(|p| p.borrow_mut().get_cloned(&key));
    match state {
        Some(Picture::Loaded { image: picture, max_side: loaded_side, downscaled, .. }) => {
            image.image = picture;
            image.loaded = true;
            if downscaled && max_side > loaded_side && let Some(app) = crate::app() {
                queue_picture_fetch(&app, session, key, max_side, false);
            }
        }
        Some(Picture::Failed(_)) => image.failed = true,
        Some(Picture::Loading) => {
            PICTURE_REQUESTS.with(|requests| {
                if let Some((_, _, pending_side)) = requests.borrow_mut().get_mut(&key) {
                    *pending_side = (*pending_side).max(max_side);
                }
            });
        }
        None => {
            if let Some(app) = crate::app() {
                queue_picture_fetch(&app, session, key, max_side, true);
            }
        }
    }
    image
}

fn images_block(images: Vec<crate::MessageImage>, gallery: bool) -> crate::MessageBlock {
    crate::MessageBlock { kind: "images".into(), images: slint::ModelRc::new(slint::VecModel::from(images)), gallery, ..crate::MessageBlock::default() }
}

/// A message block as the transcript draws it: a paragraph of image
/// references becomes an image (a single one) or a gallery, and a
/// clarp-gallery fence a gallery (iOS's MarkdownParser).
pub fn with_images(block: &clarp_engine::blocks::Block, literal: bool, session: &str, host: Option<&str>) -> Vec<crate::MessageBlock> {
    use clarp_engine::blocks::Block;
    match block {
        Block::Code { language, text } if !literal && matches!(language.as_str(), "clarp-gallery" | "gallery") => {
            match image_lines(text) {
                Some(found) => vec![images_block(
                    found.iter().map(|(a, u)| message_image(a, u, session, host, GALLERY_TILE_SIDE)).collect(),
                    true,
                )],
                None => vec![crate::view::message_block(block, literal)],
            }
        }
        Block::Prose(markdown) if !literal && markdown.contains("![") => {
            let mut out = Vec::new();
            let mut prose: Vec<&str> = Vec::new();
            for paragraph in markdown.split("\n\n") {
                match image_lines(paragraph) {
                    Some(found) => {
                        if !prose.is_empty() {
                            out.push(crate::view::message_block(&Block::Prose(prose.join("\n\n")), literal));
                            prose.clear();
                        }
                        let gallery = found.len() > 1;
                        let max_side = if gallery { GALLERY_TILE_SIDE } else { INLINE_PICTURE_SIDE };
                        out.push(images_block(
                            found.iter().map(|(a, u)| message_image(a, u, session, host, max_side)).collect(),
                            gallery,
                        ));
                    }
                    None => prose.push(paragraph),
                }
            }
            if !prose.is_empty() {
                out.push(crate::view::message_block(&Block::Prose(prose.join("\n\n")), literal));
            }
            out
        }
        _ => vec![crate::view::message_block(block, literal)],
    }
}

/// What a row's images add to its signature (they redraw when one lands).
pub fn pictures_landed() -> u64 {
    PICTURES_LANDED.with(std::cell::Cell::get)
}

/// A Host-relative media path (`/media/<asset>`); iOS also plays https
/// links, but the app only fetches from its Host, with its token.

#[cfg(test)]
mod picture_tests {
    use super::{PICTURE_SIDE, picture_pixels};

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::RgbImage::new(width, height)
            .write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("encodes");
        bytes
    }

    #[test]
    fn a_large_picture_is_kept_at_most_picture_side_and_a_small_one_whole() {
        let big = picture_pixels(&png(3840, 2160)).expect("decodes");
        assert_eq!((big.width(), big.height()), (PICTURE_SIDE, 1152));
        let small = picture_pixels(&png(400, 240)).expect("decodes");
        assert_eq!((small.width(), small.height()), (400, 240));
        assert!(super::picture_is_small(&png(400, 240)) && !super::picture_is_small(&png(3840, 2160)));
        assert!(picture_pixels(b"not an image").is_err());
    }

    #[test]
    fn gallery_and_inline_caps_downsample_4k_to_display_pixels() {
        let bytes = png(3840, 2160);
        let (tile, downscaled) = super::picture_pixels_capped(&bytes, super::GALLERY_TILE_SIDE).expect("decodes");
        assert!(downscaled);
        assert_eq!((tile.width(), tile.height()), (super::GALLERY_TILE_SIDE, 225));
        let (inline, downscaled) = super::picture_pixels_capped(&bytes, super::INLINE_PICTURE_SIDE).expect("decodes");
        assert!(downscaled);
        assert_eq!((inline.width(), inline.height()), (super::INLINE_PICTURE_SIDE, 540));
        let (small, downscaled) = super::picture_pixels_capped(&png(320, 200), super::GALLERY_TILE_SIDE).expect("decodes");
        assert!(!downscaled);
        assert_eq!((small.width(), small.height()), (320, 200));
    }
}

