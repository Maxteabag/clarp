//! One agent's publications, newest first: the images it published
//! (`GET /media`) and its artifacts (`GET /artifacts`), as one list. An
//! artifact that names a published file (`url` `/media/<id>` or `asset_id`)
//! and the file itself are one item. Both lists are read a page at a time;
//! the merged list shows an item only once neither list can still hold a
//! newer one, so paging older never puts something above what is shown.
//!
//! Files are only ever read through this engine's own Host connection (its
//! token, its origin), the agent's Host for a paired one: a peer's chat is
//! the peer engine's to load.

use std::collections::{HashMap, HashSet};

use clarp_core::json::Object;
use serde_json::Value;

use crate::{Change, Engine};
use clarp_core::tr;

// i18n-screen: artifacts

/// Images asked for per page (`GET /media`).
pub const MEDIA_PAGE: usize = 60;
/// Artifacts asked for per page (`GET /artifacts`).
pub const ARTIFACT_PAGE: usize = 40;
/// Items a load (the first, or "older") wants to show, of the current kind.
pub const WANT_STEP: usize = 40;

/// What an item is, for the filter and for how it opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Kind {
    Image,
    Video,
    Audio,
    /// Documents, research, reports, forms and files.
    Document,
    Data,
    /// Decisions and questions.
    Decision,
    #[default]
    Other,
}

impl Kind {
    /// The filter's order (after All).
    pub const ALL: [Kind; 7] = [Kind::Image, Kind::Video, Kind::Audio, Kind::Document, Kind::Data, Kind::Decision, Kind::Other];

    pub fn name(self) -> &'static str {
        match self {
            Kind::Image => "image",
            Kind::Video => "video",
            Kind::Audio => "audio",
            Kind::Document => "document",
            Kind::Data => "data",
            Kind::Decision => "decision",
            Kind::Other => "other",
        }
    }

    pub fn named(name: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// The filter's label.
    pub fn label(self) -> String {
        match self {
            // i18n: artifacts gallery, filter chip: pictures (plural noun)
            Kind::Image => tr!("Images"),
            // i18n: artifacts gallery, filter chip: videos (plural noun)
            Kind::Video => tr!("Videos"),
            // i18n: artifacts gallery, filter chip: audio files (noun)
            Kind::Audio => tr!("Audio"),
            // i18n: artifacts gallery, filter chip: documents (plural noun)
            Kind::Document => tr!("Documents"),
            // i18n: artifacts gallery, filter chip: tables and charts (noun)
            Kind::Data => tr!("Data"),
            // i18n: artifacts gallery, filter chip: decision cards (plural noun)
            Kind::Decision => tr!("Decisions"),
            // i18n: artifacts gallery, filter chip: everything else (noun)
            Kind::Other => tr!("filter" => "Other"),
        }
    }
}

/// One item of the list. `key` stays the same across pages and reloads:
/// `media:<asset_id>` for anything backed by a published file, else
/// `artifact:<artifact_id>`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Publication {
    pub key: String,
    pub kind: Kind,
    pub title: String,
    /// The caption, or the artifact's summary.
    pub summary: String,
    /// The artifact's type ("" for a file published without one).
    pub artifact_type: String,
    pub mime_type: String,
    pub file_name: String,
    /// Milliseconds since the epoch.
    pub created_at: i64,
    /// The agent's session as this engine's Host knows it.
    pub session: String,
    pub artifact_id: String,
    pub asset_id: String,
    /// Where its Host serves the file (its own `/media/` path as the Host
    /// gave it: `/media/<id>`, or an older Host's `/media/files/<id>`);
    /// "" without a file.
    pub media_url: String,
    pub bytes: i64,
    /// A recording's or film's length as its artifact gives it (0: unknown).
    pub duration_ms: i64,
}

impl Publication {
    /// The Host path its file is read from, through the agent's own Host
    /// connection; None without a published file.
    pub fn media_path(&self) -> Option<String> {
        (!self.media_url.is_empty()).then(|| self.media_url.clone())
    }
}

/// The list's state for the view.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct State {
    /// The agent's list was asked for on this Host (false: not loaded, or
    /// its Host is not read now).
    pub known: bool,
    pub loading: bool,
    /// Older items may exist: false only once both lists said they ended.
    /// A list that failed has not ended.
    pub has_more: bool,
    /// Why the images' or the artifacts' next page could not be read ("":
    /// it could); "load older" asks again.
    pub media_error: String,
    pub artifacts_error: String,
    /// The filter (None: everything).
    pub kind: Option<Kind>,
    /// The agent the list is of (its `agent_id`; "" when the roster had
    /// none and the list is read by session).
    pub agent_id: String,
}

/// One of the two lists read from the Host.
#[derive(Default)]
pub(super) struct Feed {
    rows: Vec<Value>,
    seen: HashSet<String>,
    /// The tag of the page in flight.
    pending: Option<String>,
    /// The Host said there is nothing older (a short page, no cursor, or
    /// no such list at all).
    done: bool,
    /// Why its last page failed; it is not asked again until the user
    /// asks for older ones (or reloads).
    error: String,
    /// `/media`'s `next_before`.
    cursor: String,
    /// The oldest `created_at` read, and how many rows have it (the
    /// artifacts' next page starts below it: `created_to` and `offset`).
    oldest: Option<i64>,
    at_oldest: usize,
}

impl Feed {
    /// The newest time it may still hold unread rows at: none once done.
    fn frontier(&self) -> Option<i64> {
        if self.done { None } else { Some(self.oldest.unwrap_or(i64::MAX)) }
    }
}

#[derive(Default)]
pub(super) struct Book {
    generation: u64,
    agent_id: String,
    media: Feed,
    artifacts: Feed,
    /// The Host refused `representation=flat-v1`: ask in full.
    plain: bool,
    kind: Option<Kind>,
    /// How many items of `kind` the list should show before it stops
    /// reading older pages by itself.
    want: usize,
    items: Vec<Publication>,
}

#[derive(Default)]
pub(crate) struct Publications {
    books: HashMap<String, Book>,
    generation: u64,
    /// tag -> (session, generation)
    requests: HashMap<String, (String, u64)>,
    /// tag -> (session, asset id)
    images: HashMap<String, (String, String)>,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn number(value: &Value, key: &str) -> i64 {
    value.get(key).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))).unwrap_or(0)
}

fn plain_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 180 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A path the Host gave for a published file, if it is one of its own
/// `/media/` paths: `/media/<id>`, or an older Host's `/media/files/<id>`.
/// Gives the asset id and the path (without query or fragment).
pub fn host_media_path(url: &str) -> Option<(String, String)> {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let rest = path.strip_prefix("/media/")?;
    let id = rest.strip_prefix("files/").unwrap_or(rest);
    plain_id(id).then(|| (id.to_owned(), path.to_owned()))
}

/// The canonical path of an asset on its Host.
fn canonical_media_path(asset_id: &str) -> String {
    format!("/media/{}", clarp_core::endpoint::percent_encode_segment(asset_id))
}

/// The published file an artifact stands for (its asset id): its `url` on
/// its Host's `/media/`, else its `asset_id`.
pub fn media_link(artifact: &Value) -> Option<String> {
    if let Some((id, _)) = host_media_path(text(artifact, "url")) {
        return Some(id);
    }
    let id = text(artifact, "asset_id");
    plain_id(id).then(|| id.to_owned())
}

/// Where the Host serves an asset: the row's own `/media/` path when it
/// names this asset, else the canonical one.
fn media_url_of(row: &Value, asset_id: &str) -> String {
    match host_media_path(text(row, "url")) {
        Some((id, path)) if id == asset_id => path,
        _ => canonical_media_path(asset_id),
    }
}

fn starts_with_ascii_ci(text: &str, prefix: &[u8]) -> bool {
    text.len() >= prefix.len() && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// What kind an artifact is, by its type and (for a file) its MIME type.
pub fn kind_of(artifact_type: &str, mime_type: &str) -> Kind {
    match artifact_type {
        "video" => Kind::Video,
        "audio" => Kind::Audio,
        "image" | "image_gallery" => Kind::Image,
        "file" if starts_with_ascii_ci(mime_type, b"image/") => Kind::Image,
        "file" if starts_with_ascii_ci(mime_type, b"video/") => Kind::Video,
        "file" if starts_with_ascii_ci(mime_type, b"audio/") => Kind::Audio,
        "document" | "research" | "html_form" | "file" => Kind::Document,
        "data" => Kind::Data,
        "decision" | "question" => Kind::Decision,
        "" if starts_with_ascii_ci(mime_type, b"image/") => Kind::Image,
        "" if starts_with_ascii_ci(mime_type, b"video/") => Kind::Video,
        "" if starts_with_ascii_ci(mime_type, b"audio/") => Kind::Audio,
        "" => Kind::Document,
        _ => Kind::Other,
    }
}

fn from_media(row: &Value) -> Option<Publication> {
    let id = text(row, "asset_id");
    if id.is_empty() {
        return None;
    }
    let caption = text(row, "caption");
    let name = [text(row, "file_name"), text(row, "source_name")].into_iter().find(|n| !n.is_empty()).unwrap_or_default();
    let mime = text(row, "mime_type");
    Some(Publication {
        key: format!("media:{id}"),
        kind: kind_of("", mime),
        // i18n: artifacts gallery, title of a picture with no caption or file name (noun)
        title: [caption, name].into_iter().find(|t| !t.is_empty()).map_or_else(|| tr!("Image"), str::to_owned),
        summary: if caption.is_empty() { String::new() } else { name.to_owned() },
        artifact_type: String::new(),
        mime_type: mime.to_owned(),
        file_name: name.to_owned(),
        created_at: number(row, "created_at"),
        session: text(row, "session").to_owned(),
        artifact_id: String::new(),
        asset_id: id.to_owned(),
        media_url: media_url_of(row, id),
        bytes: number(row, "size_bytes").max(number(row, "bytes")),
        duration_ms: 0,
    })
}

fn from_artifact(row: &Value) -> Option<Publication> {
    let id = text(row, "artifact_id");
    if id.is_empty() {
        return None;
    }
    let kind_name = text(row, "type");
    let mime = text(row, "mime_type");
    let asset = media_link(row).unwrap_or_default();
    let file_name = text(row, "file_name");
    // i18n: artifacts gallery, title of an artifact with no title or file name (noun: something an agent published)
    let title = [text(row, "title"), file_name].into_iter().find(|t| !t.is_empty()).map_or_else(|| tr!("Artifact"), str::to_owned);
    Some(Publication {
        key: if asset.is_empty() { format!("artifact:{id}") } else { format!("media:{asset}") },
        kind: kind_of(kind_name, mime),
        title: title.to_owned(),
        summary: text(row, "summary").to_owned(),
        artifact_type: kind_name.to_owned(),
        mime_type: mime.to_owned(),
        file_name: file_name.to_owned(),
        created_at: number(row, "created_at"),
        session: text(row, "session").to_owned(),
        artifact_id: id.to_owned(),
        media_url: if asset.is_empty() { String::new() } else { media_url_of(row, &asset) },
        asset_id: asset,
        bytes: number(row, "size_bytes"),
        duration_ms: number(row, "duration_ms"),
    })
}

/// The two lists as one, newest first, without what an unread page could
/// still put above it: rows older than `horizon` wait. A file and the
/// artifact naming it are one item: the artifact's words, the file's kind
/// when the file is a listed image; of two artifacts naming one file the
/// newer stands.
pub fn merge(media: &[Value], artifacts: &[Value], horizon: Option<i64>) -> Vec<Publication> {
    /// Everything read under one key: the listed file, the artifact that
    /// stands for it, and the newest time and largest size among them.
    #[derive(Default)]
    struct Parts {
        file: Option<Publication>,
        artifact: Option<Publication>,
        newest: i64,
        bytes: i64,
    }
    // Of two rows for one thing the newer stands (by time, then id), so the
    // result does not depend on the order rows were read in.
    let newer = |held: &Option<Publication>, item: &Publication, id: fn(&Publication) -> &str| {
        held.as_ref().is_none_or(|held| (item.created_at, id(item)) > (held.created_at, id(held)))
    };
    let mut parts: HashMap<String, Parts> = HashMap::with_capacity(media.len() + artifacts.len());
    for item in media.iter().filter_map(from_media) {
        let part = match parts.get_mut(&item.key) {
            Some(part) => part,
            None => parts.entry(item.key.clone()).or_default(),
        };
        part.newest = part.newest.max(item.created_at);
        part.bytes = part.bytes.max(item.bytes);
        if newer(&part.file, &item, |p| p.asset_id.as_str()) {
            part.file = Some(item);
        }
    }
    for item in artifacts.iter().filter_map(from_artifact) {
        let part = match parts.get_mut(&item.key) {
            Some(part) => part,
            None => parts.entry(item.key.clone()).or_default(),
        };
        part.newest = part.newest.max(item.created_at);
        part.bytes = part.bytes.max(item.bytes);
        if newer(&part.artifact, &item, |p| p.artifact_id.as_str()) {
            part.artifact = Some(item);
        }
    }
    let mut items: Vec<Publication> = parts
        .into_values()
        .filter_map(|part| {
            let Parts { file, artifact, newest, bytes } = part;
            let item = match (file, artifact) {
                (Some(file), Some(artifact)) => Publication {
                    // A listed image stays an image; the artifact gives the words.
                    kind: if file.kind == Kind::Image { Kind::Image } else { artifact.kind },
                    // Read where the Host's list said.
                    media_url: file.media_url,
                    ..artifact
                },
                (Some(item), None) | (None, Some(item)) => item,
                (None, None) => return None,
            };
            Some(Publication { created_at: newest, bytes, ..item })
        })
        .filter(|item| horizon.is_none_or(|h| item.created_at >= h))
        .collect();
    // Keys are unique: the order is total and the same on every rebuild.
    items.sort_by(|a, b| b.created_at.cmp(&a.created_at).then_with(|| b.key.cmp(&a.key)));
    items
}


mod book;
#[cfg(test)]
mod tests;

use book::Failed;

impl Engine {
    // ---- queries ---------------------------------------------------------

    /// The agent's publications, newest first (the filter is the view's).
    pub fn publications(&self, session: &str) -> &[Publication] {
        on_peer!(self.peer_ref(session), |engine, local| engine.publications(local));
        self.publications.books.get(session).map_or(&[][..], |book| book.items.as_slice())
    }

    pub fn publications_state(&self, session: &str) -> State {
        on_peer!(self.peer_ref(session), |engine, local| engine.publications_state(local));
        self.publications.books.get(session).map_or_else(State::default, Book::state)
    }

    /// An item's cached image (`file://`); None until it arrives, and for
    /// anything but an image.
    pub fn publication_image(&self, session: &str, asset_id: &str) -> Option<&str> {
        on_peer!(self.peer_ref(session), |engine, local| engine.publication_image(local, asset_id));
        self.media_source(asset_id)
    }

    /// Any listed agent's publication artifact by its id (for viewers that
    /// know only the id); peers' rows name their qualified session.
    pub fn held_publication_artifact(&self, artifact_id: &str) -> Option<Value> {
        let here = self.publications.books.values().flat_map(|book| book.artifacts.rows.iter()).find(|row| text(row, "artifact_id") == artifact_id);
        if let Some(row) = here {
            return Some(row.clone());
        }
        self.peers_publication_artifact(artifact_id)
    }

    /// Whether this engine holds a publication artifact (a peer's owner).
    pub(crate) fn holds_publication_artifact(&self, artifact_id: &str) -> bool {
        !artifact_id.is_empty() && self.publications.books.values().any(|book| book.artifacts.rows.iter().any(|row| text(row, "artifact_id") == artifact_id))
    }

    /// Drops a deleted artifact immediately from every open publications book.
    pub(crate) fn remove_publication_artifact(&mut self, artifact_id: &str) {
        if artifact_id.is_empty() {
            return;
        }
        let mut changed = false;
        for book in self.publications.books.values_mut() {
            let before = book.artifacts.rows.len();
            book.artifacts.rows.retain(|row| text(row, "artifact_id") != artifact_id);
            if book.artifacts.rows.len() != before {
                book.rebuild();
                changed = true;
            }
        }
        if changed {
            self.changes.push(Change::Publications);
        }
    }

    // ---- commands --------------------------------------------------------

    /// Reads the agent's newest publications again, from the top, as the
    /// agent the roster has under `session` now.
    pub fn load_publications(&mut self, session: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.load_publications(local));
        if session.is_empty() {
            return;
        }
        let agent_id = self.roster.find(session).map(|agent| agent.agent_id.clone()).unwrap_or_default();
        self.publications.generation += 1;
        let previous = self.publications.books.remove(session);
        // The same agent keeps its filter; another starts on everything.
        let same = previous.as_ref().is_some_and(|b| b.agent_id == agent_id);
        let book = Book {
            generation: self.publications.generation,
            agent_id,
            plain: previous.as_ref().is_some_and(|b| b.plain),
            kind: previous.as_ref().filter(|_| same).and_then(|b| b.kind),
            want: WANT_STEP,
            ..Book::default()
        };
        self.publications.requests.retain(|_, (s, _)| s != session);
        self.publications.books.insert(session.to_owned(), book);
        self.request_publications(session);
        self.changes.push(Change::Publications);
    }

    /// Loads the list when this Host has none for `session` (a peer read
    /// anew, a reconnect) or holds another agent's under it (the roster now
    /// names another agent for the session). True when it loaded.
    pub fn ensure_publications(&mut self, session: &str) -> bool {
        on_peer!(self.peer_mut(session), |engine, local| engine.ensure_publications(local));
        if session.is_empty() {
            return false;
        }
        let agent_id = self.roster.find(session).map(|agent| agent.agent_id.clone()).unwrap_or_default();
        let stale = match self.publications.books.get(session) {
            None => true,
            // A list read by session before the roster knew the agent stays
            // the agent's: the session named it then.
            Some(book) => !agent_id.is_empty() && !book.agent_id.is_empty() && book.agent_id != agent_id,
        };
        if stale {
            self.load_publications(session);
        }
        stale
    }

    /// Shows `WANT_STEP` more of the current kind, reading older pages
    /// until it has them or both lists end; a list that failed is asked
    /// again.
    pub fn load_older_publications(&mut self, session: &str) {
        on_peer!(self.peer_mut(session), |engine, local| engine.load_older_publications(local));
        let Some(book) = self.publications.books.get_mut(session) else { return };
        book.retry();
        if book.exhausted() {
            self.changes.push(Change::Publications);
            return;
        }
        book.want = book.of_kind() + WANT_STEP;
        self.request_publications(session);
        self.changes.push(Change::Publications);
    }

    /// Shows one kind (None: all); older pages are read until enough of it
    /// shows or both lists end.
    pub fn set_publication_kind(&mut self, session: &str, kind: Option<Kind>) {
        on_peer!(self.peer_mut(session), |engine, local| engine.set_publication_kind(local, kind));
        let Some(book) = self.publications.books.get_mut(session) else { return };
        if book.kind == kind {
            return;
        }
        book.kind = kind;
        book.want = WANT_STEP;
        self.request_publications(session);
        self.changes.push(Change::Publications);
    }

    fn request_publications(&mut self, session: &str) {
        let Some(book) = self.publications.books.get_mut(session) else { return };
        let generation = book.generation;
        let asks = book.asks(session);
        let mut sends = Vec::new();
        for ask in asks {
            let (prefix, path) = if ask.media { ("publications-media", "/media") } else { ("publications-artifacts", "/artifacts") };
            let tag = format!("{prefix}:{}", uuid::Uuid::new_v4().simple());
            let feed = if ask.media { &mut book.media } else { &mut book.artifacts };
            feed.pending = Some(tag.clone());
            sends.push((tag, path, ask.query));
        }
        for (tag, path, query) in sends {
            self.publications.requests.insert(tag.clone(), (session.to_owned(), generation));
            let pairs: Vec<(&str, &str)> = query.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
            self.api.get(&tag, path, &pairs);
        }
    }

    /// Fetches the images that show and are not cached yet.
    fn fetch_publication_images(&mut self, session: &str) {
        let Some(book) = self.publications.books.get(session) else { return };
        let wanted: Vec<(String, String)> = book
            .items
            .iter()
            .filter(|item| item.kind == Kind::Image && !item.asset_id.is_empty() && !item.media_url.is_empty())
            .filter(|item| !self.media_cached(&item.asset_id))
            .map(|item| (item.asset_id.clone(), item.media_url.clone()))
            .collect();
        for (asset, path) in wanted {
            if self.publications.images.values().any(|(_, id)| *id == asset) {
                continue;
            }
            let tag = format!("publications-image:{}", uuid::Uuid::new_v4().simple());
            self.publications.images.insert(tag.clone(), (session.to_owned(), asset));
            // Only ever this engine's own Host: get_bytes refuses another origin.
            self.api.get_bytes(&tag, &path);
        }
    }

    // ---- replies ---------------------------------------------------------

    /// The book a page's tag is still current for, and which list it is.
    fn page_book(&mut self, tag: &str) -> Option<(String, bool)> {
        let (session, generation) = self.publications.requests.remove(tag)?;
        let book = self.publications.books.get(&session).filter(|b| b.generation == generation)?;
        let media = tag.starts_with("publications-media:");
        let feed = if media { &book.media } else { &book.artifacts };
        (feed.pending.as_deref() == Some(tag)).then_some((session, media))
    }

    fn publications_image(&mut self, tag: &str, bytes: &[u8], content_type: &str) {
        let Some((session, asset)) = self.publications.images.remove(tag) else { return };
        if !self.publications.books.contains_key(&session) || !clarp_core::media::mime(content_type).starts_with("image/") {
            return;
        }
        if self.cache_media_file(&asset, bytes) {
            self.changes.push(Change::Publications);
        }
    }

    pub(crate) fn publications_bytes(&mut self, tag: &str, bytes: &[u8], content_type: &str) -> bool {
        if !tag.starts_with("publications-image:") {
            return false;
        }
        self.publications_image(tag, bytes, content_type);
        true
    }

    pub(crate) fn publications_json(&mut self, tag: &str, object: &Object) -> bool {
        if !tag.starts_with("publications-media:") && !tag.starts_with("publications-artifacts:") {
            return false;
        }
        let Some((session, media)) = self.page_book(tag) else { return true };
        if let Some(book) = self.publications.books.get_mut(&session) {
            book.apply(media, object);
        }
        self.changes.push(Change::Publications);
        self.fetch_publication_images(&session);
        self.request_publications(&session);
        true
    }

    pub(crate) fn publications_failure(&mut self, tag: &str, message: &str, status: u16, detail: &str) -> bool {
        if tag.starts_with("publications-image:") {
            self.publications.images.remove(tag);
            eprintln!("Engine: {tag} failed: {detail}");
            return true;
        }
        if !tag.starts_with("publications-media:") && !tag.starts_with("publications-artifacts:") {
            return false;
        }
        let Some((session, media)) = self.page_book(tag) else { return true };
        if let Some(book) = self.publications.books.get_mut(&session) {
            let failed = book.fail(media, message, status, detail);
            if failed == Failed::Stopped {
                eprintln!("Engine: {tag} failed: {detail}");
            }
        }
        self.changes.push(Change::Publications);
        self.request_publications(&session);
        true
    }
}

