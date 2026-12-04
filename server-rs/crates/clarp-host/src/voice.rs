//! Speech out at the Host's edge: what an agent says aloud becomes clips, and the apps fetch
//! and play them.
//!
//! A reply marks what is for the ear, and each marked piece waits in the agent's log as a
//! line ([`clarp_kernel::spoken`]). Here is the one that speaks them: it takes an agent's
//! next line, has an engine say it into a file under the Host's data, and tells the apps
//! where the clip is before its first byte is there, so that a listener hears the beginning
//! of a long line while its end is still being made. One line of an agent at a time, in the
//! order they were said; a few agents at once.
//!
//! Who speaks, and in which voice, is the owner's choice, read from his file each time
//! ([`crate::owner`]) by the rules of [`clarp_kernel::said`]. The engines are behind one
//! port ([`clarp_speech::speak`]): when the first cannot begin, the next does, and what was
//! begun in one voice is never begun again in another. A line nothing on this Host can say
//! is over before a clip is announced: no app waits for sound that never comes.
//!
//! What lasts is in the agent's log: the line, the clip it became, whether the clip is
//! whole, what an app said of playing it. What is held here is only how far a clip that is
//! being made has come. A Host that is started again holds nothing, and finds in the logs
//! what it still owes the ear.
//!
//! The routes answer as the Python Host's do (`clip_stream.py`, `audio_growing.py`,
//! `routes/voice_timeline.py`, `clip_records.py`, `message_audio.py`): the same statuses,
//! words and headers.

pub mod held;
mod names;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path as FilePath, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clarp_kernel::cartesia_language::{self, Language};
use clarp_kernel::herald::{self, Attempt, Herald, Moment, Play, Taken};
use clarp_kernel::languages;
use clarp_kernel::media::{self, Part};
use clarp_kernel::python;
use clarp_kernel::said::{self, Who};
use clarp_kernel::spoken::{self, Line, LineState, Meant};
use clarp_kernel::voice_profile;
use clarp_ports::clock::Clock;
use clarp_speech::cartesia::Cartesia;
use clarp_speech::gemini::{Gemini, Surface};
use clarp_speech::speak::{Mute, Speaker, said_by_the_first_that_can};
use futures_util::stream;
use serde_json::{Map, Value, json};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::time::Instant;
use toml::Table;

use crate::agent::{Spoke, View};
use crate::config::Config;
use crate::edge::{ApiError, App};
use crate::fleet::{AgentRecord, Directory, FleetHandle, Member};
use crate::hub::Hub;
use crate::media::header_text;
use crate::owner::{self, OwnerFile};
use crate::wire;

/// How long a player waits for more of a clip that is being made, and for a clip to be
/// whole (the Python Host's `CHUNK_WAIT_SEC` and `MAX_GROW_WAIT_SEC`).
const WAITS: Duration = Duration::from_secs(30);

/// How much of a clip is read and sent at a time.
const CHUNK: usize = 256 * 1024;

/// How many engines speak at once on this Host. An agent has one line spoken at a time;
/// this is how many agents are spoken for together.
const AT_ONCE: usize = 8;

/// Cap for the in-memory byte mirror of an actively growing clip. Clips within this cap
/// stream directly from RAM without per-chunk `spawn_blocking` + `pread` syscalls.
const GROWING_MEM_CAP: usize = 4 * 1024 * 1024;
/// Initial RAM buffer reservation for a growing clip (avoids early doubling copies for typical MP3s).
const GROWING_INITIAL_CAP: usize = 64 * 1024;
/// Bounded LRU cache of recently completed clips in RAM so immediate phone fetches avoid disk I/O.
const RECENT_CLIPS_CAP: usize = 64;
const RECENT_CLIPS_MAX_BYTES: usize = 8 * 1024 * 1024;
const RECENT_CLIP_ENTRY_MAX: usize = 2 * 1024 * 1024;

/// Cache-Control header for completed immutable clips under `/audio/<name>`.
const AUDIO_IMMUTABLE_CACHE: &str = "private, max-age=86400, immutable";
/// Cache-Control header for content-addressed router phrase blobs under `/audio/phrase-*.mp3`.
const PHRASE_IMMUTABLE_CACHE: &str = "private, max-age=604800, immutable";

/// Maximum entries in the bounded `clip_id -> agent_id` lookup hint table.
const CLIP_OWNER_CAP: usize = 4096;

/// How often clips nobody will play again are cleared away.
const SWEPT_EVERY: Duration = Duration::from_secs(60 * 60);

/// How many bytes of clips are kept to be played again (`REPLAY_RETAIN_MAX_BYTES`).
const KEPT_BYTES: u64 = 256 * 1024 * 1024;

/// What is written of a line on a Host whose owner turned speech off.
const SPEECH_OFF: &str = "speech out is turned off on this Host";
/// What is written of a line of an agent whose words are kept from speech providers in the
/// cloud (`cloud_speech` off): every engine this Host has is one, so it is not spoken.
pub(crate) const CLOUD_SPEECH_OFF: &str = "cloud speech is turned off for this agent";

/// The engines that speak which are built into this Host.
pub(crate) const BUILT: [&str; 5] = [
    said::CARTESIA,
    said::GEMINI,
    "deepgram",
    said::ELEVENLABS,
    "google",
];

/// The way to the one that speaks. Telling it never waits.
type QueueCounts = Arc<Mutex<HashMap<String, (usize, usize)>>>;
#[derive(Clone)]
pub struct Speaks {
    counts: QueueCounts,
    tx: mpsc::UnboundedSender<String>,
}

impl Speaks {
    pub(crate) fn counted(&self, agent: &str, lines: &[Line]) {
        use clarp_kernel::spoken::LineState;
        let n = lines
            .iter()
            .filter(|l| l.state == LineState::Queued)
            .count();
        let active = lines
            .iter()
            .filter(|l| l.state == LineState::Speaking)
            .count();
        let mut counts = self.counts.lock().unwrap_or_else(PoisonError::into_inner);
        if n + active == 0 {
            counts.remove(agent);
        } else {
            counts.insert(agent.into(), (n, active));
        }
    }
    /// An agent has something to say, or may have.
    pub fn wake(&self, agent_id: &str) {
        let _ = self.tx.send(agent_id.to_string());
    }
}

/// Who was told to speak before the one that speaks runs: kept, and spoken once it does.
pub struct Waiting {
    counts: QueueCounts,
    rx: mpsc::UnboundedReceiver<String>,
}

/// The way to the one that speaks, and what waits for it.
pub fn mouth() -> (Speaks, Waiting) {
    let (tx, rx) = mpsc::unbounded_channel();
    let counts = QueueCounts::default();
    (
        Speaks {
            tx,
            counts: counts.clone(),
        },
        Waiting { rx, counts },
    )
}

/// Everything the one that speaks is given.
pub struct Works {
    pub config: Arc<Config>,
    pub fleet: FleetHandle,
    pub hub: Arc<Hub>,
    pub clock: Arc<dyn Clock + Send + Sync>,
}

/// Whether a clip that is being made is still being made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Made {
    Making,
    Whole,
    Failed,
}

/// How far a clip that is being made has come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Progress {
    /// How many of its bytes are in its file.
    bytes: u64,
    made: Made,
}

enum GrowingBytes {
    Building(Vec<u8>),
    Whole(Bytes),
    Overflowed,
}

/// A clip that is being made: its file grows, and whoever plays it is told when it has.
struct Growing {
    name: String,
    path: PathBuf,
    progress: watch::Sender<Progress>,
    bytes: Mutex<GrowingBytes>,
}

impl Growing {
    fn now(&self) -> Progress {
        *self.progress.borrow()
    }

    fn push_bytes(&self, piece: &[u8]) {
        let mut guard = self.bytes.lock().unwrap_or_else(PoisonError::into_inner);
        if let GrowingBytes::Building(mem) = &mut *guard {
            if mem.len().saturating_add(piece.len()) <= GROWING_MEM_CAP {
                mem.extend_from_slice(piece);
            } else {
                *guard = GrowingBytes::Overflowed;
            }
        }
    }

    /// Freezes the completed in-memory buffer into a ref-counted `Bytes` with zero memcpy.
    fn freeze(&self) -> Option<Bytes> {
        let mut guard = self.bytes.lock().unwrap_or_else(PoisonError::into_inner);
        match std::mem::replace(&mut *guard, GrowingBytes::Overflowed) {
            GrowingBytes::Building(mem) => {
                let frozen = Bytes::from(mem);
                *guard = GrowingBytes::Whole(frozen.clone());
                Some(frozen)
            }
            GrowingBytes::Whole(frozen) => {
                *guard = GrowingBytes::Whole(frozen.clone());
                Some(frozen)
            }
            GrowingBytes::Overflowed => None,
        }
    }

    fn read_mem(&self, at: u64, most: usize) -> Option<Bytes> {
        let start = usize::try_from(at).ok()?;
        let guard = self.bytes.lock().unwrap_or_else(PoisonError::into_inner);
        match &*guard {
            GrowingBytes::Building(mem) => {
                if start >= mem.len() {
                    return Some(Bytes::new());
                }
                let end = start.saturating_add(most).min(mem.len());
                Some(Bytes::copy_from_slice(&mem[start..end]))
            }
            GrowingBytes::Whole(frozen) => {
                if start >= frozen.len() {
                    return Some(Bytes::new());
                }
                let end = start.saturating_add(most).min(frozen.len());
                Some(frozen.slice(start..end))
            }
            GrowingBytes::Overflowed => None,
        }
    }

    fn whole_mem(&self) -> Option<Bytes> {
        let guard = self.bytes.lock().unwrap_or_else(PoisonError::into_inner);
        match &*guard {
            GrowingBytes::Whole(frozen) => Some(frozen.clone()),
            GrowingBytes::Building(mem) => Some(Bytes::copy_from_slice(mem)),
            GrowingBytes::Overflowed => None,
        }
    }
}

struct RecentClip {
    name: String,
    bytes: Bytes,
    etag: Option<String>,
}

#[derive(Default)]
struct RecentClips {
    by_clip: HashMap<u64, RecentClip>,
    by_name: HashMap<String, u64>,
    order: VecDeque<u64>,
    total_bytes: usize,
}

impl RecentClips {
    fn insert(&mut self, clip: u64, name: String, bytes: Bytes, etag: Option<String>) {
        let size = bytes.len();
        if size == 0 || size > RECENT_CLIP_ENTRY_MAX {
            return;
        }
        if let Some(old) = self.by_clip.remove(&clip) {
            self.by_name.remove(&old.name);
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
        }
        while self.by_clip.len() >= RECENT_CLIPS_CAP
            || self.total_bytes.saturating_add(size) > RECENT_CLIPS_MAX_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.by_clip.remove(&oldest) {
                self.by_name.remove(&evicted.name);
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
            }
        }
        self.by_name.insert(name.clone(), clip);
        self.by_clip.insert(clip, RecentClip { name, bytes, etag });
        self.order.push_back(clip);
        self.total_bytes = self.total_bytes.saturating_add(size);
    }

    fn by_clip(&self, clip: u64) -> Option<Bytes> {
        self.by_clip.get(&clip).map(|entry| entry.bytes.clone())
    }

    fn by_name(&self, name: &str) -> Option<(Bytes, Option<String>)> {
        let clip = self.by_name.get(name)?;
        let entry = self.by_clip.get(clip)?;
        Some((entry.bytes.clone(), entry.etag.clone()))
    }
}

struct CachedSpeechView {
    stamp: Option<owner::FileStamp>,
    directory: Weak<Directory>,
    env_mask: u8,
    owners: Arc<Table>,
    view: Arc<voice_profile::HostView>,
}

type CartesiaCache = (
    std::time::Instant,
    Arc<Vec<Value>>,
    BTreeMap<String, String>,
);

/// A clip the herald holds for its agent's turn: what it takes to announce it then.
#[derive(Debug, Clone)]
struct HeldClip {
    agent_id: String,
    clip: u64,
    name: String,
    trace_id: Option<String>,
}

/// What the herald's own clips are called, before what any clip is called (the Python
/// Host's name for them).
const HERALD_FILE: &str = "herald-internal-";

enum OutsideClip {
    Herald,
    RingOpening,
    Announcement,
}

/// The one that speaks, and where its clips are.
pub struct Mouth {
    counts: QueueCounts,
    pub bindings_ready: tokio::sync::Notify,
    pub(crate) binding_admission: tokio::sync::RwLock<()>,
    /// Where the owner's choices and keys are read.
    owner: OwnerFile,
    /// Path to the owner's speech keys file, for cache-stamp checks without cloning `OwnerFile`.
    speech_keys_path: Option<PathBuf>,
    /// Cached `(owners, HostView)` for fast `can_speak` and `say` when config & directory are unchanged.
    speech_cache: Mutex<Option<CachedSpeechView>>,
    /// Agents with an active `speak_for` worker (`false` = running, `true` = woke again while running).
    speaking_agents: Mutex<HashMap<String, bool>>,
    /// Where clips are kept: `<data>/audio`.
    audio: PathBuf,
    /// The language the agents of this Host speak.
    language: String,
    /// Stand-ins on this machine in place of the engines' own addresses. Empty: the real.
    cartesia_at: String,
    deepgram_at: String,
    eleven_at: String,
    google_at: String,
    google_token_at: String,
    gemini_at: String,
    /// The clips that are being made now, by their number.
    growing: Mutex<HashMap<u64, Arc<Growing>>>,
    /// Recently completed clips kept in RAM for zero-disk-read playback immediately after synthesis.
    recent: Mutex<RecentClips>,
    /// The number of the newest clip. A clip's number is the moment it was begun, and no
    /// two clips of this Host have the same.
    newest: Mutex<u64>,
    at_once: Semaphore,
    fleet: FleetHandle,
    hub: Arc<Hub>,
    clock: Arc<dyn Clock + Send + Sync>,
    /// Cartesia's own list of voices as it was last fetched, its timestamp, and pre-indexed names.
    cartesia_voices: Mutex<Option<CartesiaCache>>,
    voice_names: names::Desk,
    /// Where the previews of voices are kept: `<data>/voice-previews`.
    previews: PathBuf,
    preview_locks: [tokio::sync::Mutex<()>; 16],
    /// The herald: what is held for agents whose user is with another, and whose hand is
    /// up ([`clarp_kernel::herald`]). Decisions and publication stay in order.
    /// The agents record those decisions on their own threads.
    herald: tokio::sync::Mutex<Herald<HeldClip>>,
    /// The agents whose lines wait for their call's binding to be recovered (`held.rs`).
    pub held: held::Held,
    /// What the apps were told of lines not spoken, and which turns spoke: in memory only,
    /// bounded and pruned at every write (`voice_profile::Outcomes`).
    outcomes: Mutex<voice_profile::Outcomes>,
    /// Whether the journal was told that the owner's file could not be read for
    /// [`Self::can_speak`], since it last could: told once, not at every send.
    unreadable_told: std::sync::atomic::AtomicBool,
}

/// How long Cartesia's list of voices is good for.
const LIST_KEPT: Duration = Duration::from_secs(15 * 60);

pub(crate) fn env_keys_mask() -> u8 {
    const VARS: [&str; 8] = [
        "TYPESAFE_API_KEY",
        "ELEVEN_API_KEY",
        "CARTESIA_API_KEY",
        "DEEPGRAM_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_VERTEX_API_KEY",
    ];
    let mut mask = 0u8;
    for (bit, name) in VARS.iter().enumerate() {
        if std::env::var(name)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
        {
            mask |= 1u8 << bit;
        }
    }
    mask
}

/// Zero-allocation `If-None-Match` check against an unquoted ETag value.
pub(crate) fn etag_matches(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|held| crate::tagged::matches(held, tag))
}

fn member_by_agent_id<'a>(directory: &'a Directory, agent_id: &str) -> Option<&'a Arc<Member>> {
    if let Some(member) = directory
        .named(agent_id)
        .filter(|member| member.record.agent_id == agent_id)
    {
        return Some(member);
    }
    directory
        .members
        .iter()
        .find(|member| member.record.agent_id == agent_id)
}

fn google_named_in(voices: &said::Voices) -> bool {
    let google = |text: &str| text == "google";
    google(&voices.provider)
        || google(&voices.fallback)
        || voices.agents.iter().any(|(_, entry)| {
            entry
                .iter()
                .any(|(key, value)| key == "provider" && google(value))
        })
}

impl Mouth {
    pub(crate) fn queue_counts(&self) -> (usize, usize) {
        self.counts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .fold((0, 0), |(n, a), (p, f)| (n + p, a + f))
    }
    pub(crate) fn directory(&self) -> Arc<Directory> {
        self.fleet.directory()
    }

    /// The owner's file as it is now. Nothing named, or nothing readable: an empty one.
    pub(crate) fn owners(&self) -> Table {
        self.owners_from(&self.fleet.directory())
    }

    pub(crate) fn owners_from(&self, directory: &Directory) -> Table {
        let mut file = self.owner.read().unwrap_or_default();
        owner::apply_speech_settings(&mut file, |key| directory.setting(key));
        file
    }

    /// Shared view of `config.toml` with zero cloning when no `speech.*` directory settings override it.
    pub(crate) fn owners_shared(&self, directory: &Directory) -> Arc<Table> {
        let has_override = ["speech.provider", "speech.fallback", "speech.local_voice"]
            .iter()
            .any(|key| directory.setting(key).is_some());
        if !has_override && let Some(shared) = self.owner.read_shared() {
            return shared;
        }
        Arc::new(self.owners_from(directory))
    }

    /// Checks Google TTS credential error using the shared `OwnerFile` table without cloning.
    pub(crate) fn google_voice_error_shared(&self) -> Option<&'static str> {
        match self.owner.read_shared() {
            Some(shared) => owner::google_voice_error(&shared),
            None => owner::google_voice_error(&Table::new()),
        }
    }

    /// Cartesia language code for preview ETag derivation.
    pub(crate) fn cartesia_preview_language(
        &self,
        directory: &Directory,
        owners: &Table,
    ) -> String {
        self.cartesia_language(directory, Who::default(), &owner::cartesia_model(owners))
            .code
            .to_string()
    }

    fn speech_cache_stamp(&self) -> Option<Option<owner::FileStamp>> {
        let Some(path) = self.speech_keys_path.as_deref() else {
            return Some(None);
        };
        if let Some(stamp) = owner::FileStamp::cacheable(path) {
            return Some(Some(stamp));
        }
        match std::fs::metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(None),
            _ => None,
        }
    }

    fn cached_speech_snapshot(
        &self,
        directory: &Arc<Directory>,
    ) -> Option<(Arc<Table>, Arc<voice_profile::HostView>)> {
        let stamp = self.speech_cache_stamp()?;
        let env_mask = env_keys_mask();
        let dir_ptr = Arc::as_ptr(directory);
        let guard = self
            .speech_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entry = guard.as_ref()?;
        if entry.stamp == stamp
            && entry.env_mask == env_mask
            && entry.directory.as_ptr() == dir_ptr
            && entry.directory.strong_count() > 0
        {
            Some((Arc::clone(&entry.owners), Arc::clone(&entry.view)))
        } else {
            None
        }
    }

    fn store_speech_snapshot(
        &self,
        stamp: Option<owner::FileStamp>,
        directory: &Arc<Directory>,
        env_mask: u8,
        owners: Arc<Table>,
        view: Arc<voice_profile::HostView>,
    ) {
        if self.speech_cache_stamp() == Some(stamp) {
            *self
                .speech_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(CachedSpeechView {
                stamp,
                directory: Arc::downgrade(directory),
                env_mask,
                owners,
                view,
            });
        }
    }

    /// What the speaker and the profile resolve every agent's voice from, as the owner's
    /// file, the app's choice of provider and the keys are now. Google's refusal is looked
    /// for only where an engine of Google's may speak.
    pub(crate) fn speech_view(&self, owners: &Table) -> voice_profile::HostView {
        let voices = owner::voices(owners);
        let named = google_named_in(&voices);
        let refusal = named.then(|| self.owner.google_refusal(owners)).flatten();
        speech_view_with(
            owners,
            voices,
            &|provider| self.has_key(provider, owners),
            refusal,
        )
    }

    pub async fn google_refusal(&self) -> Option<&'static str> {
        let owner = self.owner.clone();
        tokio::task::spawn_blocking(move || {
            let shared = owner.read_shared();
            let empty;
            let table: &Table = match shared.as_deref() {
                Some(table) => table,
                None => {
                    empty = Table::new();
                    &empty
                }
            };
            owner.google_refusal(table)
        })
        .await
        .unwrap_or(Some("google_id_unverifiable"))
    }

    /// Whether this agent's turns can be answered aloud: not where nothing on this Host could
    /// speak it, its speech off or no engine it would be spoken by set up
    /// ([`voice_profile::unspeakable`], issue 802). The owner's file, and where Google is named
    /// its adapters' folder, are read off the runtime's threads, as [`Self::google_refusal`]
    /// is. A read that could not be made leaves the turn as it was asked for: an owner's file
    /// that is there and cannot be read or is no TOML says nothing of its keys, and is not
    /// taken as one that names none. The journal is told once, until the file reads again.
    pub(crate) async fn can_speak(self: &Arc<Self>, record: &AgentRecord) -> bool {
        use std::sync::atomic::Ordering;
        let directory = self.fleet.directory();
        if let Some((_, view)) = self.cached_speech_snapshot(&directory) {
            self.unreadable_told.store(false, Ordering::Release);
            return !voice_profile::unspeakable(&view, speaker(record));
        }
        let mouth = Arc::clone(self);
        let record = record.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(why) = mouth.owner.unreadable() {
                if !mouth.unreadable_told.swap(true, Ordering::AcqRel) {
                    eprintln!(
                        "clarp-host: the owner's file cannot be read ({why}): a turn is \
                         answered aloud where its sender asks, until it can"
                    );
                }
                // What an app chose for the Host's speech is kept apart from that file, and
                // still holds: speech turned off from an app stays off. An agent's own entry
                // that turns it off is in the file, and is not known until the file reads.
                let mut chosen = Table::new();
                let directory = mouth.fleet.directory();
                owner::apply_speech_settings(&mut chosen, |key| directory.setting(key));
                let view = speech_view(&chosen, &|_| false, None);
                return !voice_profile::speech_off(&view, speaker(&record));
            }
            mouth.unreadable_told.store(false, Ordering::Release);
            let stamp = mouth.speech_cache_stamp();
            let env_mask = env_keys_mask();
            let owners = mouth.owners_shared(&directory);
            let voices = owner::voices(&owners);
            let named_google = google_named_in(&voices);
            let refusal = named_google
                .then(|| mouth.owner.google_refusal(&owners))
                .flatten();
            let view = Arc::new(speech_view_with(
                &owners,
                voices,
                &|provider| mouth.has_key(provider, &owners),
                refusal,
            ));
            let result = !voice_profile::unspeakable(&view, speaker(&record));
            if !named_google && let Some(stamp) = stamp {
                mouth.store_speech_snapshot(stamp, &directory, env_mask, owners, view);
            }
            result
        })
        .await
        .unwrap_or(true)
    }

    /// Whether an engine that speaks has its key.
    pub(crate) fn has_key(&self, provider: &str, owners: &Table) -> bool {
        if provider == "google" {
            owner::google_voice_error(owners).is_none()
        } else {
            OwnerFile::key_from(Some(owners), key_of(provider, owners)).is_some()
        }
    }

    /// The names of Cartesia's voices as this Host last listed them, by id, without asking
    /// anybody: what a profile calls a voice of Cartesia's. Never listed: none.
    pub(crate) fn cartesia_names(&self) -> BTreeMap<String, String> {
        self.cartesia_voices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map_or_else(BTreeMap::new, |(_, _, names)| names.clone())
    }

    /// The shared `Arc` of Cartesia's last listed voices for zero-allocation cache identity checks.
    pub(crate) fn cartesia_voices_ref(&self) -> Option<Arc<Vec<Value>>> {
        self.cartesia_voices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(_, voices, _)| Arc::clone(voices))
    }

    fn cartesia_list_at(&self) -> String {
        match self.cartesia_at.as_str() {
            "" => clarp_speech::cartesia::VOICES.to_string(),
            // A stand-in for the engine lists its voices beside where it speaks.
            stand_in => stand_in.replace("/tts/bytes", "/voices"),
        }
    }

    pub(crate) fn cached_voice_names(
        &self,
    ) -> (clarp_kernel::voice_names::Snapshot, Option<String>) {
        self.voice_names.snapshot()
    }

    pub(crate) fn cached_voice_names_sig(&self) -> Option<String> {
        self.voice_names.hash()
    }

    /// Cartesia's own list of voices: the one fetched within the last quarter of an hour,
    /// or a new one. Without a key, or when Cartesia does not answer, there is none.
    pub(crate) async fn cartesia_list(self: &Arc<Self>) -> Arc<Vec<Value>> {
        self.cartesia_rows(false, false).await.unwrap_or_default()
    }

    pub(crate) async fn cartesia_rows(
        &self,
        force: bool,
        cached_preview: bool,
    ) -> Result<Arc<Vec<Value>>, String> {
        let kept = {
            let guard = self
                .cartesia_voices
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard
                .as_ref()
                .map(|(at, voices, _)| (*at, Arc::clone(voices)))
        };
        if let Some((at, voices)) = kept
            && !force
            && (cached_preview || at.elapsed() < LIST_KEPT)
        {
            return Ok(voices);
        }
        let Some(key) = self.owner.key("cartesia") else {
            return Ok(Arc::default());
        };
        let list_at = self.cartesia_list_at();
        let fetched =
            tokio::task::spawn_blocking(move || clarp_speech::cartesia::voices(&key, &list_at));
        match fetched.await {
            Ok(Ok(voices)) => {
                let names: BTreeMap<String, String> = voices
                    .iter()
                    .filter_map(|voice| {
                        Some((
                            voice["id"].as_str()?.to_string(),
                            voice["name"].as_str()?.to_string(),
                        ))
                    })
                    .collect();
                let voices = Arc::new(voices);
                let now = (std::time::Instant::now(), Arc::clone(&voices), names);
                *self
                    .cartesia_voices
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(now);
                Ok(voices)
            }
            Ok(Err(why)) => Err(why),
            Err(_) => Err("Cartesia catalogue thread ended".into()),
        }
    }

    pub(crate) async fn legacy_preview(
        &self,
        session: &str,
        voice: &str,
        text: &str,
    ) -> Result<String, String> {
        let directory = self.fleet.directory();
        let owners = self.owners_shared(&directory);
        let provider = owner::voices(&owners).provider;
        if provider == "none" {
            return Err("server audio is disabled: no voice provider".into());
        }
        // A text played for an agent whose words stay off the cloud is not sent to be spoken.
        let kept_off = directory
            .named(session)
            .is_some_and(|member| !member.record.speaks_to_cloud());
        if kept_off {
            return Err(CLOUD_SPEECH_OFF.into());
        }
        let preview = self
            .preview(&provider, voice, text, Audition::Text(session))
            .await?;
        let Preview::Temporary(bytes) = preview else {
            return Err("text preview unexpectedly cached".into());
        };
        let (_, name, path, mut clip) = self.new_clip(session).map_err(|e| e.to_string())?;
        let write = tokio::task::spawn_blocking(move || {
            clip.write_all(&bytes).inspect_err(|_| {
                let _ = std::fs::remove_file(&path);
            })
        })
        .await
        .map_err(|_| "preview writer ended".to_string())?;
        write.map_err(|e| e.to_string())?;
        self.hub.publish(json!({"type":"audio","url":format!("/audio/{name}"),"name":name,"session":session,"preview":true}),self.now_ms());
        Ok(name)
    }
    /// Only the requested voice can populate its cache. When another voice
    /// answers we return the bytes to the requesting client for this play.
    pub(crate) async fn preview(
        &self,
        provider: &str,
        voice: &str,
        text: &str,
        audition: Audition<'_>,
    ) -> Result<Preview, String> {
        let owners = self.owners_shared(&self.fleet.directory());
        self.preview_with(&owners, provider, voice, text, audition)
            .await
    }

    pub(crate) async fn preview_with(
        &self,
        owners: &Table,
        provider: &str,
        voice: &str,
        text: &str,
        audition: Audition<'_>,
    ) -> Result<Preview, String> {
        let (name, session) = match audition {
            Audition::Catalogue(key) | Audition::Narration(key) => (Some(key), ""),
            Audition::Text(session) => (None, session),
        };

        let voices = owner::voices(owners);
        let directory = self.fleet.directory();
        let persona = if matches!(audition, Audition::Narration(_)) {
            clarp_kernel::controller_narration::PERSONA
        } else {
            directory
                .named(session)
                .map_or("", |m| m.record.persona.as_str())
        };
        let who = Who {
            agent_id: directory
                .named(session)
                .map_or("", |m| m.record.agent_id.as_str()),
            name: persona,
            persona,
            session,
        };
        let cartesia = (provider == said::CARTESIA || voices.fallback == said::CARTESIA)
            .then(|| self.cartesia_language(&directory, who, &owner::cartesia_model(owners)));

        let prefix = if matches!(audition, Audition::Narration(_)) {
            "narration-"
        } else {
            ""
        };
        let cache_filename =
            name.map(
                |key| match cartesia.as_ref().filter(|_| provider == said::CARTESIA) {
                    Some(language) => format!("{prefix}{key}-{}.mp3", language.code),
                    None => format!("{prefix}{key}.mp3"),
                },
            );
        let _lock = if let Some(name) = name {
            let bucket =
                name.bytes().next().unwrap_or_default() as usize % self.preview_locks.len();
            Some(self.preview_locks[bucket].lock().await)
        } else {
            None
        };
        let (directory_handle, file) = if let Some(cache_filename) = cache_filename {
            let previews = self.previews.clone();
            let owner_uid = nix::unistd::geteuid().as_raw();
            let probed = tokio::task::spawn_blocking(move || {
                let dir = match crate::files::open(&previews, true) {
                    Ok(dir) => dir,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        std::fs::DirBuilder::new()
                            .recursive(true)
                            .mode(0o700)
                            .create(&previews)
                            .map_err(|e| {
                                if previews.is_symlink() {
                                    "preview cache unavailable".to_string()
                                } else {
                                    e.to_string()
                                }
                            })?;
                        crate::files::open(&previews, true)
                            .map_err(|_| "preview cache unavailable".to_string())?
                    }
                    Err(_) => return Err("preview cache unavailable".to_string()),
                };
                let file = crate::files::beneath(&dir, &cache_filename);
                if let Some(hit) = preview_hit(&file, owner_uid) {
                    let hit = match hit {
                        Preview::Cached(opened, total) if total <= CHUNK as u64 => {
                            if let Ok(len) = usize::try_from(total)
                                && let Ok(bytes) = read_from_open(&opened, 0, len)
                                && bytes.len() == len
                            {
                                Preview::Temporary(Bytes::from(bytes))
                            } else {
                                Preview::Cached(opened, total)
                            }
                        }
                        other => other,
                    };
                    return Ok((Some(dir), Some(file), Some(hit)));
                }
                Ok((Some(dir), Some(file), None))
            })
            .await
            .map_err(|_| "preview cache thread ended".to_string())??;
            if let Some(hit) = probed.2 {
                return Ok(hit);
            }
            (probed.0, probed.1)
        } else {
            (None, None)
        };
        let primary = self
            .engine(
                owners,
                provider,
                if name.is_none() {
                    SpeechUse::TextPreview
                } else {
                    SpeechUse::VoicePreview
                },
                cartesia.clone(),
            )
            .ok_or_else(|| format!("no engine named {provider} is built"))?;
        let route = said::Route {
            provider: provider.into(),
            voice: (name.is_some() || provider == "google").then(|| voice.to_string()),
            fallback: voices.fallback.clone(),
        };
        let resolve =
            |engine: &str| resolved_voice(owners, &voices, who, Some(voice), &route, engine);
        let fallback = route.fallback.as_str();
        let fallback = if fallback != provider
            && fallback != "none"
            && !fallback.is_empty()
            && self.has_key(fallback, owners)
        {
            let chosen = resolve(fallback);
            self.engine(
                owners,
                fallback,
                if name.is_none() && matches!(provider, "cartesia" | "elevenlabs") {
                    SpeechUse::TextPreview
                } else {
                    SpeechUse::Turn
                },
                cartesia,
            )
            .zip(chosen)
        } else {
            None
        };
        let voice = resolve(provider).unwrap_or_default();
        let direct = name.is_some();
        let text = text.to_string();
        let _slot = self.at_once.acquire().await;
        tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::new();
            let line = clarp_speech::speak::Line {
                text: &text,
                voice: &voice,
            };
            let mut collect = |part: &[u8]| bytes.extend_from_slice(part);
            let result = if direct {
                primary.speak(line, &mut collect)
            } else {
                primary.speak_turn(line, &mut collect)
            };
            if let Err(error) = result {
                let why = match error {
                    Mute::Unavailable(why) | Mute::Failed { why, .. } => why,
                };
                if !matches!(
                    why.as_str(),
                    "voice_unavailable" | "google_id_collision" | "google_id_unverifiable"
                ) && let Some((engine, voice)) = fallback
                {
                    bytes.clear();
                    if engine
                        .speak_turn(
                            clarp_speech::speak::Line {
                                text: &text,
                                voice: &voice,
                            },
                            &mut |part| bytes.extend_from_slice(part),
                        )
                        .is_ok()
                    {
                        return Ok(Preview::Temporary(Bytes::from(bytes)));
                    }
                }
                return Err(why);
            }
            let Some(file) = file else {
                return Ok(Preview::Temporary(Bytes::from(bytes)));
            };
            // The file and its staging name are relative to the directory opened for this fill.
            let _directory = directory_handle;
            let part = file.with_extension(format!("{}.part", crate::ids::hex(4)));
            let mut made = std::fs::OpenOptions::new()
                .mode(0o600)
                .create_new(true)
                .write(true)
                .open(&part)
                .map_err(|e| e.to_string())?;
            if let Err(e) = made
                .write_all(&bytes)
                .and_then(|()| std::fs::rename(&part, &file))
            {
                let _ = std::fs::remove_file(part);
                return Err(e.to_string());
            }
            Ok(Preview::Temporary(Bytes::from(bytes)))
        })
        .await
        .map_err(|_| "speech engine thread ended".to_string())?
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpeechUse {
    Turn,
    VoicePreview,
    TextPreview,
}

pub(crate) enum Audition<'a> {
    Catalogue(&'a str),
    Narration(&'a str),
    Text(&'a str),
}

pub(crate) enum Preview {
    Cached(std::fs::File, u64),
    Temporary(Bytes),
}

// Keep the checked file open until the response is read, even if its name is replaced.
fn preview_hit(path: &FilePath, owner: u32) -> Option<Preview> {
    let file = crate::files::open(path, false).ok()?;
    let meta = file.metadata().ok()?;
    (meta.is_file() && meta.uid() == owner).then(|| Preview::Cached(file, meta.len()))
}

impl Preview {
    pub fn send(self, range: &str) -> Response {
        self.send_inner(range, None, None)
    }

    pub(crate) fn send_tagged(self, range: &str, etag: &str, cache_control: &str) -> Response {
        self.send_inner(range, Some(etag), Some(cache_control))
    }

    fn send_inner(self, range: &str, etag: Option<&str>, cache_control: Option<&str>) -> Response {
        let mut response = match self {
            Self::Cached(file, total) => {
                let part = media::byte_range(range, total);
                if matches!(part, Part::Missing) {
                    return no_such_part(&total.to_string(), true);
                }
                let file = Arc::new(file);
                part_of(
                    "audio/mpeg",
                    part,
                    total,
                    &total.to_string(),
                    |first, length| {
                        chunked_body(first, length, move |at, most| {
                            read_from_open(&file, at, most)
                        })
                    },
                )
            }
            Self::Temporary(bytes) => {
                let total = bytes.len() as u64;
                let part = media::byte_range(range, total);
                let mut headers = vec![
                    (header::CONTENT_TYPE, "audio/mpeg".into()),
                    (header::ACCEPT_RANGES, "bytes".into()),
                ];
                let (status, body) = match part {
                    Part::Missing => return no_such_part(&total.to_string(), true),
                    Part::Whole => (StatusCode::OK, bytes),
                    Part::Bytes { first, last } => {
                        headers.push((
                            header::CONTENT_RANGE,
                            format!("bytes {first}-{last}/{total}"),
                        ));
                        (
                            StatusCode::PARTIAL_CONTENT,
                            bytes.slice(first as usize..=last as usize),
                        )
                    }
                };
                headers.push((header::CONTENT_LENGTH, body.len().to_string()));
                answer(status, headers, Body::from(body))
            }
        };
        if let Some(tag) = etag
            && let Ok(value) = HeaderValue::from_str(&format!("\"{tag}\""))
        {
            response.headers_mut().insert(header::ETAG, value);
        }
        if let Some(cc) = cache_control
            && let Ok(value) = HeaderValue::from_str(cc)
        {
            response.headers_mut().insert(header::CACHE_CONTROL, value);
        }
        response
    }
}

pub(crate) fn preview_not_modified(tag: &str, cache_control: &'static str) -> Response {
    let mut response = StatusCode::NOT_MODIFIED.into_response();
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&format!("\"{tag}\"")) {
        headers.insert(header::ETAG, value);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    response
}

impl Waiting {
    /// Starts the one that speaks, on the Host's runtime, and answers the way to its clips.
    pub fn run(mut self, works: Works) -> Arc<Mouth> {
        let audio = works.config.data_dir.join("audio");
        let mouth = Arc::new(Mouth {
            counts: self.counts.clone(),
            bindings_ready: Default::default(),
            binding_admission: Default::default(),
            speech_keys_path: works.config.speech_keys.clone(),
            owner: OwnerFile::new(works.config.speech_keys.clone()),
            speech_cache: Mutex::default(),
            speaking_agents: Mutex::default(),
            unreadable_told: std::sync::atomic::AtomicBool::new(false),
            newest: Mutex::new(newest_clip(&audio)),
            audio,
            language: works.config.speech_language.clone(),
            cartesia_at: works.config.cartesia_endpoint.clone(),
            deepgram_at: works.config.deepgram_voice_endpoint.clone(),
            eleven_at: works.config.eleven_voice_endpoint.clone(),
            google_at: works.config.google_voice_endpoint.clone(),
            google_token_at: works.config.google_token_endpoint.clone(),
            gemini_at: works.config.gemini_endpoint.clone(),
            growing: Mutex::default(),
            recent: Mutex::default(),
            at_once: Semaphore::new(AT_ONCE),
            fleet: works.fleet,
            hub: works.hub,
            clock: works.clock,
            cartesia_voices: Mutex::default(),
            voice_names: names::Desk::new(works.config.data_dir.join("voice-names.json")),
            preview_locks: Default::default(),
            previews: works.config.data_dir.join("voice-previews"),
            herald: tokio::sync::Mutex::default(),
            held: held::Held::default(),
            outcomes: Mutex::default(),
        });
        let speaking = mouth.clone();
        tokio::spawn(async move {
            speaking.bindings_ready.notified().await;
            while let Some(agent_id) = self.rx.recv().await {
                if speaking.claim_speaker(&agent_id) {
                    tokio::spawn(speaking.clone().speak_for(agent_id));
                }
            }
        });
        let sweeping = mouth.clone();
        tokio::spawn(async move {
            loop {
                let (audio, now) = (sweeping.audio.clone(), sweeping.clock.now_ms());
                let _ = tokio::task::spawn_blocking(move || sweep(&audio, now)).await;
                tokio::time::sleep(SWEPT_EVERY).await;
            }
        });
        mouth
    }
}

/// The largest number a clip in this directory has: no new clip gets one below it.
fn newest_clip(audio: &FilePath) -> u64 {
    let Ok(entries) = std::fs::read_dir(audio) else {
        return 0;
    };
    let made = entries.flatten().filter_map(|entry| {
        let name = entry.file_name().into_string().ok()?;
        u64::try_from(said::clip_named(&name)?.0).ok()
    });
    made.max().unwrap_or(0)
}

/// Clears away the clips nobody will play again: the ones older than a line is kept in
/// mind, and the oldest beyond what is kept in bytes.
fn sweep(audio: &FilePath, now_ms: i64) {
    let Ok(entries) = std::fs::read_dir(audio) else {
        return;
    };
    let mut clips: Vec<(i64, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            // A herald's clip is a clip, under its own beginning of a name.
            let (made, _) = said::clip_named(name.strip_prefix(HERALD_FILE).unwrap_or(&name))?;
            Some((made, entry.metadata().ok()?.len(), entry.path()))
        })
        .collect();
    clips.sort_by_key(|clip| std::cmp::Reverse(clip.0));
    let mut kept = 0_u64;
    for (made, bytes, path) in clips {
        kept = kept.saturating_add(bytes);
        if now_ms - made > spoken::KEPT_FOR_MS || kept > KEPT_BYTES {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Allocate the ordinary audio URL before offering a copy to any cache.
fn save_outside_clip(
    audio: &FilePath,
    session: &str,
    now: i64,
    prefix: &str,
    sound: &[u8],
) -> Option<(String, PathBuf)> {
    if sound.is_empty() {
        return None;
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(audio)
        .ok()?;
    // A name of its own: the moment it was made, and the next when that is taken.
    for later in 0..100 {
        let name = format!("{prefix}{}", said::clip_name(Some(session), now + later));
        let path = audio.join(&name);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path);
        match file {
            Ok(mut file) => {
                return match file.write_all(sound) {
                    Ok(()) => Some((name, path)),
                    Err(_) => {
                        let _ = std::fs::remove_file(&path);
                        None
                    }
                };
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return None,
        }
    }
    None
}

/// Google's own code for a failure, when an engine's error begins with one.
fn google_code(why: &str) -> Option<String> {
    let code = why.split(':').next().unwrap_or("").trim().to_lowercase();
    let known = voice_profile::google_words(&code).is_some()
        || voice_profile::google_reason(&code).is_some();
    known.then_some(code)
}

/// The voice the one resolver hands `provider` for this agent (`voice_profile::provider_voice`),
/// as the door the owner's file names for Gemini knows it.
fn resolved_voice(
    file: &Table,
    voices: &said::Voices,
    who: Who<'_>,
    stored: Option<&str>,
    route: &said::Route,
    provider: &str,
) -> Option<String> {
    let view = voice_profile::HostView {
        voices: voices.clone(),
        ..speech_view(file, &|_| true, None)
    };
    let agent = voice_profile::Agent { who, stored };
    let voice = voice_profile::provider_voice(&view, agent, route, provider).voice;
    let voice = voice.filter(|voice| !voice.is_empty())?;
    if provider == said::GEMINI {
        return Some(voices.gemini_voice_at(&voice, owner::gemini(file).vertex));
    }
    Some(voice)
}

/// Who says a line, as the owner's file and the agent decide it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Chosen {
    /// The owner turned speech off: nothing is said, and nobody is told.
    Silent,
    /// Nothing on this Host can say it, for the reason the agent's profile shows
    /// (`clarp_kernel::voice_profile`), with the provider that would have said it.
    Nobody {
        why: String,
        reason: &'static str,
        provider: String,
    },
    /// These engines, tried in this order, each with the voice it speaks in.
    By(Vec<(String, String)>),
}

fn speech_view_with(
    file: &Table,
    voices: said::Voices,
    has_key: &dyn Fn(&str) -> bool,
    google_refusal: Option<&str>,
) -> voice_profile::HostView {
    voice_profile::HostView {
        voices,
        deepgram_model: owner::text_at(file, &["deepgram", "model"])
            .unwrap_or_else(|| "flux-haley-en".into()),
        keys: BUILT
            .iter()
            .filter(|provider| has_key(provider))
            .map(|provider| (*provider).to_string())
            .collect(),
        google_refusal: google_refusal.map(str::to_string),
        ..voice_profile::HostView::default()
    }
}

/// The voices the owner's file and the agent give each engine, and which engines can speak:
/// what the speaker and the profile both resolve from. Read now: nothing of it is kept.
pub(crate) fn speech_view(
    file: &Table,
    has_key: &dyn Fn(&str) -> bool,
    google_refusal: Option<&str>,
) -> voice_profile::HostView {
    speech_view_with(file, owner::voices(file), has_key, google_refusal)
}

/// An agent as the resolver needs it.
pub(crate) fn speaker(record: &AgentRecord) -> voice_profile::Agent<'_> {
    voice_profile::Agent {
        who: Who {
            agent_id: &record.agent_id,
            name: &record.persona,
            persona: &record.persona,
            session: &record.session,
        },
        stored: Some(record.voice_id.as_str()).filter(|voice| !voice.is_empty()),
    }
}

/// Which engines say an agent's line, and in which voices: what the one resolver hands
/// each engine the owner chose for it and the one he chose to be tried after it, each that
/// can say it. A voice of Gemini's goes through the door the owner's file names for it.
fn chosen(view: &voice_profile::HostView, file: &Table, agent: voice_profile::Agent<'_>) -> Chosen {
    match voice_profile::speaking_order(view, agent) {
        Ok(by) => {
            let vertex = owner::gemini(file).vertex;
            let at_door = |(provider, voice): (String, String)| {
                let voice = if provider == said::GEMINI {
                    view.voices.gemini_voice_at(&voice, vertex)
                } else {
                    voice
                };
                (provider, voice)
            };
            Chosen::By(by.into_iter().map(at_door).collect())
        }
        // The owner turned speech off for the Host: nothing is said, and nobody is told. An
        // agent whose own entry turns it off while the Host speaks is told so.
        Err(unheard) if unheard.provider == "none" && view.voices.provider == "none" => {
            Chosen::Silent
        }
        Err(unheard) => {
            let persona = python::text(agent.who.persona);
            let provider = unheard.provider;
            let why = match unheard.reason {
                voice_profile::PROVIDER_OFF => SPEECH_OFF.to_string(),
                voice_profile::NOT_CONFIGURED if !BUILT.contains(&provider.as_str()) => {
                    format!("the engine {provider} is not built into this Host")
                }
                voice_profile::NOT_CONFIGURED => {
                    format!("the {provider} api_key is not configured")
                }
                _ => format!("no {provider} voice configured for {persona}"),
            };
            Chosen::Nobody {
                why,
                reason: unheard.reason,
                provider,
            }
        }
    }
}

fn eleven_model(file: &Table) -> String {
    owner::text_at(file, &["elevenlabs", "model"]).unwrap_or_else(|| "eleven_flash_v2_5".into())
}

/// The configured primary voice, before checking credentials or constructing a speaker.
/// Google and Deepgram select the model through the engine's voice name.
pub(crate) fn phrase_voices(
    mouth: &Mouth,
    directory: &Directory,
    file: &Table,
    record: &AgentRecord,
) -> Vec<(clarp_kernel::router::phrases::Voice, bool, Option<Language>)> {
    let voices = owner::voices(file);
    let who = Who {
        agent_id: &record.agent_id,
        name: &record.persona,
        persona: &record.persona,
        session: &record.session,
    };
    let route = voices.route(who);
    if route.provider == "none" {
        return Vec::new();
    }
    let stored = Some(record.voice_id.as_str()).filter(|voice| !voice.is_empty());
    [(&route.provider, true), (&route.fallback, false)]
        .into_iter()
        .filter_map(|(provider, primary)| {
            let voice = resolved_voice(file, &voices, who, stored, &route, provider)?;
            let model = match provider.as_str() {
                said::CARTESIA => owner::cartesia_model(file),
                said::GEMINI => owner::gemini(file).model,
                said::ELEVENLABS => eleven_model(file),
                "deepgram" | "google" => voice.clone(),
                _ => return None,
            };
            let cartesia = (provider == said::CARTESIA)
                .then(|| mouth.cartesia_language(directory, who, &model));
            Some((
                clarp_kernel::router::phrases::Voice {
                    provider: provider.clone(),
                    voice,
                    model,
                    language: cartesia.as_ref().map(|language| language.code.to_string()),
                },
                primary,
                cartesia,
            ))
        })
        .collect()
}

/// The name of the key an engine needs, as the owner's file is asked for it.
fn key_of(provider: &str, file: &Table) -> &'static str {
    match provider {
        said::CARTESIA => "cartesia",
        "deepgram" => "deepgram",
        said::ELEVENLABS => "elevenlabs",
        said::GEMINI if owner::gemini(file).vertex => "vertex",
        said::GEMINI => "gemini",
        _ => "",
    }
}

impl Mouth {
    fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<u64, Arc<Growing>>> {
        self.growing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The clip with this number, when it is being made here or was a moment ago.
    fn growing(&self, clip: u64) -> Option<Arc<Growing>> {
        self.held().get(&clip).cloned()
    }

    /// The clip whose file has this name, while it is being made.
    fn growing_named(&self, name: &str) -> Option<Arc<Growing>> {
        let held = self.held();
        let found = held.values().find(|growing| growing.name == name);
        found
            .filter(|growing| growing.now().made == Made::Making)
            .cloned()
    }

    fn recent_by_clip(&self, clip: u64) -> Option<Bytes> {
        self.recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_clip(clip)
    }

    fn recent_by_name(&self, name: &str) -> Option<(Bytes, Option<String>)> {
        self.recent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .by_name(name)
    }

    fn cartesia_language(&self, directory: &Directory, who: Who<'_>, model: &str) -> Language {
        let overrides = languages::languages(directory.setting(languages::AGENT_LANGUAGES_KEY));
        let default =
            languages::selected(directory.setting(languages::LANGUAGE_KEY), &self.language);
        let first = cartesia_language::agent_speech_language(&overrides, Some(who), &default);
        cartesia_language::language_for(first, model)
    }

    fn engine_for_agent(
        &self,
        file: &Table,
        provider: &str,
        directory: &Directory,
        record: &AgentRecord,
    ) -> Option<Box<dyn Speaker>> {
        let cartesia = (provider == said::CARTESIA).then(|| {
            self.cartesia_language(directory, speaker(record).who, &owner::cartesia_model(file))
        });
        self.engine(file, provider, SpeechUse::Turn, cartesia)
    }

    /// An engine of this Host, with its key read where the owner keeps it at the moment it
    /// is needed.
    fn engine(
        &self,
        file: &Table,
        provider: &str,
        usage: SpeechUse,
        cartesia: Option<Language>,
    ) -> Option<Box<dyn Speaker>> {
        let keys = self.owner.clone();
        let key = key_of(provider, file);
        let read = Box::new(move || keys.key(key));
        match provider {
            "google" => {
                // Both legs must stay on the same side of the stand-in boundary.
                if self.google_at.is_empty() != self.google_token_at.is_empty() {
                    return None;
                }
                let owner = self.owner.clone();
                Some(Box::new(clarp_speech::google_voice::GoogleVoice {
                    endpoint: self.google_at.clone(),
                    token_url: self.google_token_at.clone(),
                    allowed: clarp_kernel::voices::google_has,
                    account: Box::new(move || {
                        let shared = owner.read_shared();
                        let empty;
                        let file: &Table = match shared.as_deref() {
                            Some(table) => table,
                            None => {
                                empty = Table::new();
                                &empty
                            }
                        };
                        if let Some(code) = owner.google_refusal(file) {
                            return Err(code.into());
                        }
                        owner::google_voice_account(file).map_err(str::to_string)
                    }),
                }))
            }
            said::ELEVENLABS => Some(Box::new(clarp_speech::eleven_voice::ElevenVoice {
                key: read,
                model: if usage == SpeechUse::VoicePreview {
                    "eleven_multilingual_v2".into()
                } else {
                    eleven_model(file)
                },
                speed: if usage == SpeechUse::VoicePreview {
                    1.0
                } else {
                    file.get("elevenlabs")
                        .and_then(|v| v.get("speed"))
                        .and_then(|v| v.as_float().or_else(|| v.as_integer().map(|n| n as f64)))
                        .unwrap_or(1.2)
                },
                base: self.eleven_at.clone(),
                file: usage == SpeechUse::TextPreview,
            })),
            "deepgram" => Some(Box::new(clarp_speech::deepgram_voice::DeepgramVoice {
                key: read,
                base: self.deepgram_at.clone(),
            })),
            said::CARTESIA => {
                let language = cartesia?;
                let engine = Cartesia::new(owner::cartesia_model(file), language.code, read)
                    .with_language_fallback(language.unsupported);
                Some(Box::new(match self.cartesia_at.as_str() {
                    "" => engine,
                    stand_in => engine.at(stand_in),
                }))
            }
            said::GEMINI => {
                let choice = owner::gemini(file);
                let surface = if choice.vertex {
                    Surface::Vertex
                } else {
                    Surface::GeminiApi
                };
                let engine = Gemini::new(choice.model, surface, read);
                Some(Box::new(match self.gemini_at.as_str() {
                    "" => engine,
                    stand_in => engine.at(stand_in),
                }))
            }
            _ => None,
        }
    }

    fn claim_speaker(&self, agent_id: &str) -> bool {
        let mut active = self
            .speaking_agents
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pending) = active.get_mut(agent_id) {
            *pending = true;
            return false;
        }
        active.insert(agent_id.to_owned(), false);
        true
    }

    fn finish_speaker(&self, agent_id: &str) -> bool {
        let mut active = self
            .speaking_agents
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(pending) = active.get_mut(agent_id)
            && *pending
        {
            *pending = false;
            return true;
        }
        active.remove(agent_id);
        false
    }

    fn next_clip_number(&self) -> u64 {
        let mut newest = self.newest.lock().unwrap_or_else(PoisonError::into_inner);
        let now = u64::try_from(self.now_ms()).unwrap_or(0);
        let number = now.max(*newest + 1);
        *newest = number;
        number
    }

    /// A new clip of this agent's: its number, its name, and its file, which is empty.
    fn new_clip(&self, session: &str) -> std::io::Result<(u64, String, PathBuf, std::fs::File)> {
        let mut ensured_dir = false;
        loop {
            let number = self.next_clip_number();
            let name = said::clip_name(Some(session), i64::try_from(number).unwrap_or(i64::MAX));
            let path = self.audio.join(&name);
            let made = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path);
            match made {
                Ok(file) => return Ok((number, name, path, file)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) if !ensured_dir && error.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(&self.audio)?;
                    ensured_dir = true;
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Says an agent's lines for as long as it has one that waits. An agent's lines are
    /// taken one at a time, so whoever else speaks for it meanwhile finds nothing to take.
    async fn speak_for(self: Arc<Self>, agent_id: String) {
        loop {
            loop {
                // A few at once: the rest wait here, before a line is taken, so that a line
                // that was taken is one that is being said.
                let _slot = self.at_once.acquire().await;
                let directory = self.fleet.directory();
                let Some(member) = member_by_agent_id(&directory, &agent_id) else {
                    break;
                };
                let Ok(Some(claimed)) = member.agent.claim_line().await else {
                    break;
                };
                let looked_at = directory.focus.as_deref() == Some(agent_id.as_str());
                Self::say(&self, member, claimed.line, claimed.owner_reply, looked_at).await;
            }
            if !self.finish_speaker(&agent_id) {
                return;
            }
        }
    }

    /// A line nothing said, or not all of it: it is over, and why is written. The apps are
    /// told when their user should know.
    /// `told`: why, as the agent's profile says it, and the provider that would have said it;
    /// a turn is told once a reason (`voice_profile::Outcomes`), in words made from the reason
    /// and the provider's name, never from an engine's text. Nothing: nobody is told.
    async fn unsaid(
        &self,
        member: &Member,
        line: &Line,
        clip: Option<u64>,
        why: &str,
        told: Option<(&'static str, String)>,
    ) {
        let ended = member
            .agent
            .line_ended(line.id.clone(), clip, Err(why.to_string()));
        let Some((reason, provider)) = told else {
            let _ = ended.await;
            return;
        };
        if !matches!(ended.await, Ok(true)) {
            return;
        }
        let record = &member.record;
        let trace = line.trace_id.as_deref().unwrap_or("");
        let now = self.now_ms();
        let (first, partly) = {
            let mut outcomes = self.outcomes();
            let partly = outcomes.partly(&record.agent_id, trace, now);
            (outcomes.tell(&record.agent_id, trace, reason, now), partly)
        };
        if !first {
            return;
        }
        let code = google_code(why).unwrap_or_default();
        let label = voice_profile::provider_row(&provider).0;
        let label = if provider.is_empty() {
            String::new()
        } else {
            label
        };
        let message = voice_profile::google_words(&code).map_or_else(
            || voice_profile::not_spoken_words(reason, &label, &record.persona, partly),
            str::to_string,
        );
        let event = wire::tts_error(record, &message, reason, &provider, trace);
        self.hub.publish(event, now);
    }

    fn outcomes(&self) -> std::sync::MutexGuard<'_, voice_profile::Outcomes> {
        self.outcomes.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn opening_audio(
        &self,
        agent: &str,
        turn: u64,
    ) -> Result<Option<Value>, crate::agent::Unavailable> {
        let _guard = self.binding_admission.read().await;
        self.fleet
            .opening_audio(agent, turn)
            .await?
            .map(|raw| {
                serde_json::from_slice(&raw)
                    .map_err(|e| crate::agent::Unavailable::new(e.to_string()))
            })
            .transpose()
    }

    async fn tag_opening(&self, event: &mut Value, turn: u64) {
        let Ok(Some(tag)) = self
            .opening_audio(event["agent_id"].as_str().unwrap_or(""), turn)
            .await
        else {
            return;
        };
        add_opening_tag(event, &tag);
    }

    async fn speech_snapshot(
        self: &Arc<Self>,
        directory: &Arc<Directory>,
    ) -> (Arc<Table>, Arc<voice_profile::HostView>) {
        if let Some(hit) = self.cached_speech_snapshot(directory) {
            return hit;
        }
        let mouth = Arc::clone(self);
        let dir = Arc::clone(directory);
        tokio::task::spawn_blocking(move || {
            let stamp = mouth.speech_cache_stamp();
            let env_mask = env_keys_mask();
            let owners = mouth.owners_shared(&dir);
            let voices = owner::voices(&owners);
            let named_google = google_named_in(&voices);
            let refusal = named_google
                .then(|| mouth.owner.google_refusal(&owners))
                .flatten();
            let view = Arc::new(speech_view_with(
                &owners,
                voices,
                &|provider| mouth.has_key(provider, &owners),
                refusal,
            ));
            if !named_google && let Some(stamp) = stamp {
                mouth.store_speech_snapshot(
                    stamp,
                    &dir,
                    env_mask,
                    Arc::clone(&owners),
                    Arc::clone(&view),
                );
            }
            (owners, view)
        })
        .await
        .unwrap_or_else(|_| {
            let owners = self.owners_shared(directory);
            let view = Arc::new(self.speech_view(&owners));
            (owners, view)
        })
    }

    /// Says one line. Replies to the owner and bound call openings are offered at
    /// once. The herald decides when to offer the other lines.
    async fn say(
        self: &Arc<Self>,
        member: &Arc<Member>,
        line: Line,
        owner_reply: bool,
        looked_at: bool,
    ) {
        // A clip's event number is kept in its line. Do not offer the clip
        // until the event history can publish that number.
        if self.hub.event_numbers_pending() {
            self.hub.event_numbers_ready().await;
        }
        let record = &member.record;
        // An agent whose words stay off speech providers in the cloud is not spoken: this Host
        // has no engine that speaks on this machine.
        if !record.speaks_to_cloud() {
            return self
                .unsaid(member, &line, None, CLOUD_SPEECH_OFF, None)
                .await;
        }
        // An agent whose call's binding was not recovered speaks only once it is: tried now.
        if !self.held.may_speak(&record.agent_id).await {
            return self
                .unsaid(member, &line, None, "opening lookup unavailable", None)
                .await;
        }
        let directory = self.fleet.directory();
        let (opening_res, (owners, view)) = tokio::join!(
            self.opening_audio(&record.agent_id, line.turn),
            self.speech_snapshot(&directory),
        );
        let opening = match opening_res {
            Ok(None) => None,
            Ok(Some(tag)) if tag["skip"] != true => Some(tag),
            Ok(Some(_)) => {
                return self
                    .unsaid(member, &line, None, "listen-first opening fenced", None)
                    .await;
            }
            Err(_) => {
                return self
                    .unsaid(member, &line, None, "opening lookup unavailable", None)
                    .await;
            }
        };
        let (by, unavailable) = match chosen(&view, &owners, speaker(record)) {
            Chosen::Silent => return self.unsaid(member, &line, None, SPEECH_OFF, None).await,
            Chosen::Nobody {
                why,
                reason,
                provider,
            } => {
                let route = view.voices.route(speaker(record).who);
                if reason == voice_profile::PROVIDER_OFF || route.fallback.is_empty() {
                    let told = Some((reason, provider));
                    return self.unsaid(member, &line, None, &why, told).await;
                }
                (
                    vec![(route.provider, route.voice.unwrap_or_default())],
                    Some(why),
                )
            }
            Chosen::By(by) => (by, None),
        };
        let engines: Vec<(Box<dyn Speaker>, String, String)> = by
            .iter()
            .filter_map(|(provider, voice)| {
                Some((
                    self.engine_for_agent(&owners, provider, &directory, record)?,
                    voice.clone(),
                    provider.clone(),
                ))
            })
            .collect();
        let text = said::announced(&line.text, line.first, &record.persona, looked_at);
        let mouth_clip = Arc::clone(self);
        let session_name = record.session.clone();
        let new_clip = tokio::task::spawn_blocking(move || mouth_clip.new_clip(&session_name))
            .await
            .unwrap_or_else(|_| Err(std::io::Error::other("clip creation thread ended")));
        let (clip, name, path, mut file) = match new_clip {
            Ok(new) => new,
            Err(error) => {
                let why = format!("the clip's file could not be made: {error}");
                let told = Some((voice_profile::HOST_FAILED, String::new()));
                return self.unsaid(member, &line, None, &why, told).await;
            }
        };
        remember_clip_owner(clip, &record.agent_id);
        let start = Progress {
            bytes: 0,
            made: Made::Making,
        };
        let growing = Arc::new(Growing {
            name: name.clone(),
            path: path.clone(),
            progress: watch::channel(start).0,
            bytes: Mutex::new(GrowingBytes::Building(Vec::with_capacity(
                GROWING_INITIAL_CAP,
            ))),
        });
        self.held().insert(clip, growing.clone());
        let direct = owner_reply || opening.is_some();
        let (begun, raised) = if direct {
            // The file is reachable as it grows. Give the listener its event before
            // waiting for the agent's clip write or beginning synthesis.
            let mut event = wire::audio(record, clip, &name, line.trace_id.as_deref());
            if let Some(tag) = &opening {
                add_opening_tag(&mut event, tag);
            }
            let event_id = self.hub.publish(event, self.now_ms());
            let begun = member.agent.line_begun(
                line.id.clone(),
                (clip, name),
                by[0].clone(),
                Some(event_id),
            );
            (begun, None)
        } else {
            let ours = HeldClip {
                agent_id: record.agent_id.clone(),
                clip,
                name: name.clone(),
                trace_id: line.trace_id.clone(),
            };
            let signs = i64::try_from(text.chars().count()).unwrap_or(i64::MAX);
            let mut heralding = self.herald.lock().await;
            let directory = self.fleet.directory();
            let open = open_session(&directory);
            let at = Moment {
                open: &open,
                now_ms: self.now_ms(),
            };
            let settings = herald_settings(&directory);
            let taken =
                heralding.ingest((&record.session, ours), (Some(signs), true), at, settings);
            let (event_id, raised) = match taken {
                Taken::Decided(plays) => (self.tell(&directory, plays, Some(clip), None), None),
                Taken::Raise(attempt) => (None, Some(attempt)),
            };
            let begun =
                member
                    .agent
                    .line_begun(line.id.clone(), (clip, name), by[0].clone(), event_id);
            (begun, raised)
        };
        if !matches!(begun.await, Ok(true)) {
            if !direct {
                self.herald
                    .lock()
                    .await
                    .withdraw(&record.session, |held| held.clip == clip);
            }
            growing.progress.send_replace(Progress {
                bytes: 0,
                made: Made::Failed,
            });
            self.held().remove(&clip);
            let _ = std::fs::remove_file(&path);
            return;
        }
        if let Some(attempt) = raised {
            // The agent raises its hand while its reply is being said into the clip.
            tokio::spawn(self.clone().raise(attempt, member.clone()));
        }
        let sink = growing.clone();
        let started = self
            .hub
            .capture
            .as_ref()
            .filter(|c| c.settings().allows("voice"))
            .map(|_| std::time::Instant::now());
        let made = tokio::task::spawn_blocking(move || {
            if let Some(why) = unavailable {
                return (Err((why, false)), 0, None);
            }
            let listed: Vec<(&dyn Speaker, &str)> = engines
                .iter()
                .map(|(engine, voice, _)| (engine.as_ref(), voice.as_str()))
                .collect();
            let mut written = 0_u64;
            let mut broken: Option<String> = None;
            let said = said_by_the_first_that_can(&listed, &text, &mut |piece| {
                if broken.is_some() {
                    return;
                }
                match file.write_all(piece) {
                    Ok(()) => {
                        written += piece.len() as u64;
                        sink.push_bytes(piece);
                        sink.progress.send_replace(Progress {
                            bytes: written,
                            made: Made::Making,
                        });
                    }
                    Err(error) => broken = Some(error.to_string()),
                }
            });
            let spoke = match (said, broken) {
                (_, Some(error)) => Err((format!("the clip could not be written: {error}"), true)),
                (Ok((place, _)), None) => Ok((engines[place].2.clone(), engines[place].1.clone())),
                (Err(Mute::Unavailable(why) | Mute::Failed { why, .. }), None) => Err((why, false)),
            };
            let etag = if spoke.is_ok() {
                file.metadata().ok().map(|meta| file_etag(&meta))
            } else {
                None
            };
            (spoke, written, etag)
        });
        let (spoke, written, etag) = match made.await {
            Ok(made) => made,
            Err(_) => (
                Err(("the engine's thread ended".to_string(), true)),
                0,
                None,
            ),
        };
        if let Some(c) = &self.hub.capture {
            c.synthesis(self.now_ms(), spoke.is_ok(), written, started);
        }
        let frozen = if spoke.is_ok() {
            growing.freeze()
        } else {
            None
        };
        // Whoever plays the clip as it grows hears at once that it grows no more.
        growing.progress.send_replace(Progress {
            bytes: written,
            made: match spoke {
                Ok(_) => Made::Whole,
                Err(_) => Made::Failed,
            },
        });
        if let Some(bytes) = frozen {
            self.recent
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(clip, growing.name.clone(), bytes, etag);
        }
        match spoke {
            Ok((provider, voice)) => {
                let trace = line.trace_id.as_deref().unwrap_or("");
                let now = self.now_ms();
                self.outcomes().spoke(&record.agent_id, trace, now);
                let said = Spoke {
                    bytes: written,
                    provider,
                    voice,
                };
                let _ = member
                    .agent
                    .line_ended(line.id.clone(), Some(clip), Ok(said))
                    .await;
            }
            Err((why, host_failed)) => {
                // A clip nothing came of is no file before anybody is told so, and is not
                // played later either.
                if !direct {
                    self.herald
                        .lock()
                        .await
                        .withdraw(&record.session, |held| held.clip == clip);
                }
                if written == 0 {
                    let _ = std::fs::remove_file(&path);
                }
                // Why, as the agent's profile says it, or an outage of the engine; Google's
                // own code decides for itself.
                let told = if host_failed {
                    Some((voice_profile::HOST_FAILED, String::new()))
                } else {
                    let code = google_code(&why);
                    let failed =
                        voice_profile::clip_failure(&view, speaker(record), code.as_deref());
                    Some((failed.reason, failed.provider))
                };
                self.unsaid(member, &line, Some(clip), &why, told).await;
            }
        }
        // From here on the clip is found by its line.
        self.held().remove(&clip);
    }
}

// ---- the herald --------------------------------------------------------------------------------

fn add_opening_tag(event: &mut Value, tag: &Value) {
    if let Some(fields) = tag["tag"].as_object() {
        for (k, v) in fields {
            event[k] = v.clone();
        }
    }
}

/// The session of the agent that is open; empty when none is.
fn open_session(directory: &Directory) -> String {
    let open = directory
        .focus
        .as_deref()
        .and_then(|open| member_by_agent_id(directory, open));
    open.map_or_else(String::new, |member| member.record.session.clone())
}

/// How the owner has set the herald.
fn herald_settings(directory: &Directory) -> herald::Settings {
    herald::Settings::stored(
        directory.setting(herald::DISABLED_KEY),
        directory.setting(herald::SHORT_KEY),
        directory.setting(herald::BYPASS_KEY),
    )
}

impl Mouth {
    /// Tells the apps of what the herald says is played now, in its order, and writes on
    /// each clip's line the event it was told with. `this` is a clip whose line is written
    /// by whoever asks (it is being begun): the event it was told with is answered, when it
    /// is among them. `herald_file` is the herald's own clip, when one was made.
    fn tell(
        &self,
        directory: &Directory,
        plays: Vec<Play<HeldClip>>,
        this: Option<u64>,
        herald_file: Option<&str>,
    ) -> Option<u64> {
        let mut told_this = None;
        for play in plays {
            match play {
                Play::Herald { session } => {
                    if let Some(name) = herald_file {
                        self.hub
                            .publish(wire::herald(&session, name), self.now_ms());
                    }
                }
                Play::Clip {
                    clip: held, across, ..
                } => {
                    let Some(member) = member_by_agent_id(directory, &held.agent_id) else {
                        continue;
                    };
                    let trace = held.trace_id.as_deref();
                    let event = if across {
                        wire::audio_across(&member.record, held.clip, &held.name, trace)
                    } else {
                        wire::audio(&member.record, held.clip, &held.name, trace)
                    };
                    let event_id = self.hub.publish(event, self.now_ms());
                    if this == Some(held.clip) {
                        told_this = Some(event_id);
                    } else {
                        member.agent.line_announced(held.clip, event_id, across);
                    }
                }
            }
        }
        told_this
    }

    /// An agent raises its hand: the herald's words in the agent's own voice, in a clip of
    /// their own; then what the herald says of it is played. When the user has turned to
    /// the agent meanwhile, the clip is nobody's.
    async fn raise(self: Arc<Self>, attempt: Attempt, member: Arc<Member>) {
        let made = self.herald_clip(&member.record).await;
        let mut heralding = self.herald.lock().await;
        let directory = self.fleet.directory();
        let open = open_session(&directory);
        let at = Moment {
            open: &open,
            now_ms: self.now_ms(),
        };
        let plays = heralding.made(&attempt, made.is_some(), at);
        let played = plays.iter().any(|play| matches!(play, Play::Herald { .. }));
        let name = made.as_ref().map(|(name, _)| name.as_str());
        self.tell(&directory, plays, None, name);
        drop(heralding);
        if let (Some((_, path)), false) = (made, played) {
            let _ = std::fs::remove_file(path);
        }
    }

    /// The herald's clip for an agent: its name and its file. `None`: nothing on this Host
    /// can say it now.
    async fn herald_clip(&self, record: &AgentRecord) -> Option<(String, PathBuf)> {
        let text = herald::words(&record.persona, &record.session);
        self.clip_of(record, text, OutsideClip::Herald).await
    }

    /// A line an agent says outside any turn, in its own voice, as a clip of its own: the
    /// name of its file, which `/audio/<name>` hands out. A ring's opening line is one: it
    /// is voiced when the ring is placed, so that answering plays it at once. `None`:
    /// nothing on this Host can say it now.
    pub async fn said_outside_a_turn(&self, record: &AgentRecord, text: &str) -> Option<String> {
        let made = self
            .clip_of(record, text.to_string(), OutsideClip::RingOpening)
            .await;
        made.map(|(name, _)| name)
    }

    /// Something said aloud outside every turn and told to the apps at once, as a clip
    /// that is played whichever agent is open: a question the router of spoken messages
    /// asks as an agent, or a word of its own (a speaker with no session). Where nothing on
    /// this Host can say it, nothing is said. Answers whether it was.
    pub(crate) async fn announce(&self, speaker: &AgentRecord, text: &str) -> bool {
        let Some((name, _)) = self
            .clip_of(speaker, text.to_string(), OutsideClip::Announcement)
            .await
        else {
            return false;
        };
        let session = Some(speaker.session.as_str()).filter(|session| !session.is_empty());
        self.hub
            .publish(wire::announcement(session, &name), self.now_ms());
        true
    }

    /// Plays again what an agent last said aloud: its newest clip, told to the apps once
    /// more. Answers whether it has one.
    pub(crate) async fn again(&self, member: &Member) -> bool {
        let view = member.agent.view();
        let lines = view.speech.lines().iter().rev();
        let last = lines
            .filter_map(|line| Some((line.turn, wire::audio_kept(&member.record, line)?)))
            .next();
        let Some((turn, mut clip)) = last else {
            return false;
        };
        self.tag_opening(&mut clip, turn).await;
        clip["replay"] = json!(true);
        self.hub.publish(clip, self.now_ms());
        true
    }

    /// A clip of `text` in an agent's voice: its name and its file.
    async fn clip_of(
        &self,
        record: &AgentRecord,
        text: String,
        purpose: OutsideClip,
    ) -> Option<(String, PathBuf)> {
        // Nothing is said in the voice of an agent whose words stay off the cloud.
        if !record.speaks_to_cloud() {
            return None;
        }
        let directory = self.fleet.directory();
        let (owners, view) = match self.cached_speech_snapshot(&directory) {
            Some(hit) => hit,
            None => {
                let owners = self.owners_shared(&directory);
                let view = Arc::new(self.speech_view(&owners));
                (owners, view)
            }
        };
        let mut agent = speaker(record);
        let prefix = match purpose {
            OutsideClip::Herald => {
                agent.stored = Some(herald::voice_input(&record.voice_id));
                HERALD_FILE
            }
            OutsideClip::RingOpening if !said::has_voice(agent.stored) => {
                // A voice named by the agent's route speaks even when its stored map is empty.
                view.voices
                    .route(agent.who)
                    .voice
                    .filter(|voice| !voice.is_empty())?;
                ""
            }
            OutsideClip::Announcement if !said::has_voice(agent.stored) => return None,
            OutsideClip::RingOpening | OutsideClip::Announcement => "",
        };
        let Chosen::By(by) = chosen(&view, &owners, agent) else {
            return None;
        };
        let engines = by
            .iter()
            .filter_map(|(provider, voice)| {
                Some((
                    self.engine_for_agent(&owners, provider, &directory, record)?,
                    voice.clone(),
                ))
            })
            .collect();
        self.make_clip(record, text, prefix, engines, false)
            .await
            .ok()
            .flatten()
            .map(|(name, path, _)| (name, path))
    }

    pub(crate) async fn make_announcement(
        &self,
        record: &AgentRecord,
        text: String,
        owners: &Table,
        voice: &clarp_kernel::router::phrases::Voice,
        primary: bool,
        cartesia: Option<Language>,
    ) -> Result<Option<(String, Option<Vec<u8>>)>, Mute> {
        if !said::has_voice(Some(&record.voice_id)) || !record.speaks_to_cloud() {
            return Ok(None);
        }
        let engine = self
            .has_key(&voice.provider, owners)
            .then(|| self.engine(owners, &voice.provider, SpeechUse::Turn, cartesia))
            .flatten();
        let engines = engine
            .into_iter()
            .map(|engine| (engine, voice.voice.clone()))
            .collect();
        Ok(self
            .make_clip(record, text, "", engines, primary)
            .await?
            .map(|(name, _, bytes)| (name, bytes)))
    }

    async fn make_clip(
        &self,
        record: &AgentRecord,
        text: String,
        prefix: &'static str,
        engines: Vec<(Box<dyn Speaker>, String)>,
        retain: bool,
    ) -> Result<Option<(String, PathBuf, Option<Vec<u8>>)>, Mute> {
        let (audio, session, now) = (self.audio.clone(), record.session.clone(), self.now_ms());
        let made = tokio::task::spawn_blocking(move || {
            let listed: Vec<(&dyn Speaker, &str)> = engines
                .iter()
                .map(|(engine, voice)| (engine.as_ref(), voice.as_str()))
                .collect();
            let mut sound = Vec::new();
            let said = said_by_the_first_that_can(&listed, &text, &mut |piece| {
                sound.extend_from_slice(piece);
            });
            said?;
            let clip = save_outside_clip(&audio, &session, now, prefix, &sound);
            Ok(clip.map(|(name, path)| {
                let keep = retain && sound.len() <= clarp_kernel::router::phrases::MAX_CLIP;
                (name, path, keep.then_some(sound))
            }))
        });
        made.await.unwrap_or(Ok(None))
    }

    /// The user opened an agent: what the herald held of it is played.
    pub(crate) async fn opened(&self, session: &str) {
        let mut heralding = self.herald.lock().await;
        let plays = heralding.opened(session);
        self.tell(&self.fleet.directory(), plays, None, None);
    }

    /// A message went to an agent: for a minute its answer is the one that is waited for,
    /// and what the herald held of it is played.
    pub(crate) async fn sent(&self, session: &str) {
        let mut heralding = self.herald.lock().await;
        let plays = heralding.sent(session, self.now_ms());
        self.tell(&self.fleet.directory(), plays, None, None);
    }

    /// The user said something. A yes with the name of an agent whose hand is up lets what
    /// it holds be played; a no leaves it held. Answers whether it was one of the two: what
    /// was said is then a word to the herald, and no message for an agent.
    pub(crate) async fn heard(&self, text: &str) -> bool {
        let mut heralding = self.herald.lock().await;
        let directory = self.fleet.directory();
        let name_of = |session: &str| -> String {
            let member = directory.by_session(session);
            member.map_or_else(String::new, |member| member.record.persona.clone())
        };
        let (granted, declined, plays) = heralding.said(text, &name_of);
        self.tell(&directory, plays, None, None);
        !(granted.is_empty() && declined.is_empty())
    }
}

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

fn remember_clip_owner(clip: u64, agent_id: &str) {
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
fn clip_of(directory: &Directory, clip: u64) -> Option<(Arc<Member>, Line)> {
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
fn clip_named(directory: &Directory, name: &str) -> Option<(Arc<Member>, Line)> {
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

fn plain(status: StatusCode, text: &'static str) -> Response {
    ApiError::plain(status, text).into_response()
}

/// What a file is, by its name.
fn kind_of(path: &FilePath) -> &'static str {
    match path.extension().and_then(|end| end.to_str()) {
        Some("mp3") => "audio/mpeg",
        _ => "application/octet-stream",
    }
}

/// Up to `most` bytes from an already-open file starting at `at`, via `pread`.
fn read_from_open(file: &std::fs::File, at: u64, most: usize) -> std::io::Result<Vec<u8>> {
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

fn chunked_body(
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
fn answer(status: StatusCode, said: Vec<(header::HeaderName, String)>, body: Body) -> Response {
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

fn part_of(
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
fn no_such_part(of: &str, as_a_file: bool) -> Response {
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

fn file_etag(meta: &std::fs::Metadata) -> String {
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

fn attach_cache_headers(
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

async fn send_file_async(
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

fn send_clip_bytes(bytes: Bytes, range: Option<(u64, Option<u64>)>) -> Response {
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

fn no_such_clip_response() -> Response {
    let said = vec![
        (header::CONTENT_TYPE, "text/plain".to_string()),
        (header::CONNECTION, "close".to_string()),
    ];
    answer(StatusCode::NOT_FOUND, said, Body::from("no such clip"))
}

/// A clip that is whole, as the Python Host serves one by its number: all of it, or the
/// part a player asks for, read the way that Host reads it for a clip.
async fn send_clip_async(path: PathBuf, range: Option<(u64, Option<u64>)>) -> Response {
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
fn as_it_grows(growing: Arc<Growing>) -> Response {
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
async fn part_as_it_grows(growing: Arc<Growing>, range: (u64, Option<u64>)) -> Response {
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

// ---- the routes -------------------------------------------------------------------------------

pub fn routes() -> Router<App> {
    Router::new()
        .route("/audio/", get(nothing_named))
        .route("/audio/{*name}", get(audio))
        .route("/clips/ack", post(ack))
        .route("/clips/recoverable", get(recoverable))
        .route("/clips/message", get(of_message))
        .route("/clips/{clip}/stream", get(clip_stream))
        .route("/clips/{clip}/complete.mp3", get(clip_complete))
}

async fn nothing_named() -> Response {
    plain(StatusCode::FORBIDDEN, "forbidden")
}

/// `GET /audio/<name>`: a clip by the name of its file. One that is being made is sent as
/// it grows; one that is whole is sent as a file, in parts when a player asks for parts.
async fn audio(State(app): State<App>, Path(name): Path<String>, headers: HeaderMap) -> Response {
    // Nothing outside the place where clips are kept is anybody's to fetch.
    if matches!(name.as_str(), "" | ".") || name.split('/').any(|part| part == "..") {
        return plain(StatusCode::FORBIDDEN, "forbidden");
    }
    if name.contains(['/', '\0']) {
        return plain(StatusCode::NOT_FOUND, "not found");
    }
    let range = header_text(&headers, "range");
    if clarp_kernel::router::phrases::blob_name(&name) {
        return match app.router.phrases.audio(&app, &name).await {
            Some(bytes) => {
                if range.is_empty() && etag_matches(&headers, &name) {
                    return preview_not_modified(&name, PHRASE_IMMUTABLE_CACHE);
                }
                Preview::Temporary(bytes.into()).send_tagged(&range, &name, PHRASE_IMMUTABLE_CACHE)
            }
            None => plain(StatusCode::NOT_FOUND, "not found"),
        };
    }
    if let Some(growing) = app.mouth.growing_named(&name) {
        return as_it_grows(growing);
    }
    if let Some((bytes, etag)) = app.mouth.recent_by_name(&name) {
        if range.is_empty()
            && let Some(tag) = etag.as_deref()
            && etag_matches(&headers, tag)
        {
            return preview_not_modified(tag, AUDIO_IMMUTABLE_CACHE);
        }
        return match etag.as_deref() {
            Some(tag) => Preview::Temporary(bytes).send_tagged(&range, tag, AUDIO_IMMUTABLE_CACHE),
            None => {
                let mut response = Preview::Temporary(bytes).send(&range);
                attach_cache_headers(&mut response, None, Some(AUDIO_IMMUTABLE_CACHE));
                response
            }
        };
    }
    send_file_async(
        app.mouth.audio.join(&name),
        range,
        Some(&headers),
        Some(AUDIO_IMMUTABLE_CACHE),
    )
    .await
}

/// `GET /clips/<number>/stream`: a clip by its number, in the shape the player asks for.
/// While it is being made: as a stream, or the part that was asked for as far as the clip
/// has come. Once it is over: its file.
async fn clip_stream(
    State(app): State<App>,
    Path(clip): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(number) = python::int(&clip) else {
        return plain(StatusCode::BAD_REQUEST, "bad clip id");
    };
    // A number no clip has is no clip.
    let clip = u64::try_from(number).ok();
    let range = said::clip_range(&header_text(&headers, "range"));
    let growing = clip.and_then(|clip| app.mouth.growing(clip));
    if let Some(growing) = &growing {
        match growing.now().made {
            Made::Making => {
                return match range {
                    Some(range) => part_as_it_grows(growing.clone(), range).await,
                    None => as_it_grows(growing.clone()),
                };
            }
            Made::Whole => {
                if let Some(bytes) = growing.whole_mem() {
                    return send_clip_bytes(bytes, range);
                }
            }
            Made::Failed => {}
        }
    }
    if let Some(bytes) = clip.and_then(|clip| app.mouth.recent_by_clip(clip)) {
        return send_clip_bytes(bytes, range);
    }
    let path = growing.map(|growing| growing.path.clone()).or_else(|| {
        let (_, line) = clip_of(&app.fleet.directory(), clip?)?;
        Some(app.mouth.audio.join(line.clip?))
    });
    match path {
        Some(path) => send_clip_async(path, range).await,
        None => no_such_clip_response(),
    }
}

/// `GET /clips/<number>/complete.mp3`: the whole clip, once it is whole. A player that
/// cannot play a stream asks here and waits.
async fn clip_complete(
    State(app): State<App>,
    Path(clip): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(number) = python::int(&clip) else {
        return plain(StatusCode::BAD_REQUEST, "bad clip id");
    };
    let Ok(clip) = u64::try_from(number) else {
        return plain(StatusCode::NOT_FOUND, "not found");
    };
    let range = header_text(&headers, "range");
    if let Some(bytes) = app.mouth.recent_by_clip(clip) {
        return Preview::Temporary(bytes).send(&range);
    }
    let until = Instant::now() + WAITS;
    loop {
        if let Some(growing) = app.mouth.growing(clip) {
            let mut heard = growing.progress.subscribe();
            let over = heard.wait_for(|progress| progress.made != Made::Making);
            let made = match tokio::time::timeout_at(until, over).await {
                Ok(Ok(progress)) => progress.made,
                _ => Made::Making,
            };
            return match made {
                Made::Whole => {
                    if let Some(bytes) = growing.whole_mem() {
                        return Preview::Temporary(bytes).send(&range);
                    }
                    send_file_async(growing.path.clone(), range, None, None).await
                }
                Made::Failed => plain(StatusCode::GONE, "clip failed"),
                Made::Making => plain(StatusCode::GATEWAY_TIMEOUT, "clip not complete"),
            };
        }
        if let Some(bytes) = app.mouth.recent_by_clip(clip) {
            return Preview::Temporary(bytes).send(&range);
        }
        let Some((_, line)) = clip_of(&app.fleet.directory(), clip) else {
            return plain(StatusCode::NOT_FOUND, "not found");
        };
        let whole = match line.state {
            LineState::Failed => return plain(StatusCode::GONE, "clip failed"),
            LineState::Spoken => line.clip.map(|name| app.mouth.audio.join(name)),
            _ => None,
        };
        if let Some(path) = whole
            && tokio::fs::metadata(&path)
                .await
                .is_ok_and(|meta| meta.is_file())
        {
            return send_file_async(path, range, None, None).await;
        }
        if Instant::now() >= until {
            return plain(StatusCode::GATEWAY_TIMEOUT, "clip not complete");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn bad(why: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, why)
}

/// `POST /clips/ack` with `{clip_id, url, status, error}`: an app says what became of a
/// clip in its hands: it has it, it holds it back, it plays it, it played it, it could not.
async fn ack(State(app): State<App>, body: Bytes) -> Result<Json<Value>, ApiError> {
    // No body at all is an empty one, as the Python Host reads it.
    let said: Map<String, Value> = if body.is_empty() {
        Map::new()
    } else {
        match serde_json::from_slice(&body) {
            Ok(Value::Object(said)) => said,
            _ => return Err(bad("bad json")),
        }
    };
    let status = crate::edge::body_text(&said, "status")?;
    let meant = spoken::clip_meant(said.get("clip_id")).map_err(|_| bad("bad clip_id"))?;
    let url = crate::edge::body_text(&said, "url")?;
    let error = crate::edge::body_text(&said, "error")?;
    let error = (!error.is_empty()).then_some(error);
    if !spoken::PLAYED.contains(&status) {
        return Err(bad("bad status"));
    }
    let directory = app.fleet.directory();
    let found = match meant {
        Meant::Clip(clip) => clip_of(&directory, clip),
        // By the name at the end of its address.
        Meant::ByAddress => match url.rsplit('/').next() {
            Some(name) if !name.is_empty() => clip_named(&directory, name),
            _ => None,
        },
        Meant::NoClip => None,
    };
    let played_event = match status {
        "play-start" => Some("play_start"),
        "play-ok" => Some("play_end"),
        "play-fail" => Some("play_fail"),
        _ => None,
    };
    let identity = if matches!(meant, Meant::Clip(_)) {
        found
            .as_ref()
            .map(|(m, line)| (m.record.session.clone(), line.trace_id.clone()))
    } else {
        None
    };
    let updated = match found.and_then(|(member, line)| Some((member, line.clip_id?, line))) {
        Some((member, clip, line)) => {
            let agent = &member.record.agent_id;
            let turn = line.turn;
            app.audio
                .playback(&app)
                .await?
                .record(
                    agent.clone(),
                    member.agent.clone(),
                    line,
                    status.to_string(),
                    error.map(str::to_string),
                    app.clock.now_ms(),
                )
                .await?;
            crate::audio::said(&app, agent, clip, turn, status).await;
            true
        }
        None => false,
    };
    if let Some(event) = played_event {
        let trace = said
            .get("trace_id")
            .filter(|v| clarp_kernel::python::truthy(v))
            .cloned()
            .unwrap_or_else(|| json!(identity.as_ref().and_then(|(_, t)| t.as_ref())));
        crate::voice_timeline::record(
            &app,
            event,
            json!({"trace_id":trace,"session":identity.as_ref().map(|(s,_)|s),
            "detail":{"clip_id":said.get("clip_id").and_then(|v| v.as_i64().or_else(||v.as_str()?.parse().ok())),"url":(!url.is_empty()).then_some(url),"error":error}}),
        );
    }
    Ok(Json(json!({ "ok": true, "updated": updated })))
}

/// The clips of the agents a request is about, with whose they are: every agent's, or one
/// session's.
fn lines_of(directory: &Directory, session: &str) -> Vec<(Arc<Member>, Arc<View>)> {
    if !session.is_empty() {
        return directory
            .by_session(session)
            .map(|member| vec![(member.clone(), member.agent.view())])
            .unwrap_or_default();
    }
    directory
        .members
        .iter()
        .map(|member| (member.clone(), member.agent.view()))
        .collect()
}

/// `GET /clips/recoverable?session=`: the clips an app may have missed, as they were
/// announced. An app that was not listening asks when it listens again.
async fn recoverable(
    State(app): State<App>,
    Query(asked): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let session = asked.get("session").map_or("", |session| session.trim());
    let directory = app.fleet.directory();
    let views = lines_of(&directory, session);
    let clips: Vec<(&AgentRecord, &Line)> = views
        .iter()
        .flat_map(|(member, view)| {
            let lines = view.speech.lines().iter();
            lines.map(move |line| (&member.record, line))
        })
        .filter(|(_, line)| line.clip_id.is_some())
        .collect();
    let receipts = app.audio.playback_if_kept(&app).await;
    let shown: Vec<_> = clips
        .iter()
        .map(|(record, line)| {
            receipts.map_or(std::borrow::Cow::Borrowed(*line), |book| {
                book.shown(&record.agent_id, line)
            })
        })
        .collect();
    let lines: Vec<&Line> = shown.iter().map(AsRef::as_ref).collect();
    let mut opening_cache: HashMap<(String, u64), Option<Value>> = HashMap::new();
    let mut events = Vec::new();
    for place in spoken::offered_again(&lines, app.clock.now_ms()) {
        let (record, line) = clips[place];
        if let Some(mut event) = wire::audio_of(record, line) {
            let key = (record.agent_id.clone(), line.turn);
            if !opening_cache.contains_key(&key) {
                let fetched = app
                    .mouth
                    .opening_audio(&record.agent_id, line.turn)
                    .await
                    .ok()
                    .flatten();
                opening_cache.insert(key.clone(), fetched);
            }
            if let Some(Some(tag)) = opening_cache.get(&key) {
                add_opening_tag(&mut event, tag);
            }
            events.push(event);
        }
    }
    Ok(Json(json!({ "events": events })))
}

/// `GET /clips/message?session=&message_id=`: the clips of one reply, to be played again.
/// All of what the reply said aloud, or nothing: half of it is never played.
async fn of_message(
    State(app): State<App>,
    Query(asked): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let given = |name: &str| asked.get(name).map_or("", |value| value.trim());
    let (session, message) = (given("session"), given("message_id"));
    let too_long = session.chars().count() > 256 || message.chars().count() > 1024;
    if session.is_empty() || message.is_empty() || too_long {
        return Err(bad("session and message_id required"));
    }
    let unavailable = || {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "Retained audio is unavailable for this message",
        )
    };
    let member = app.member(session).ok_or_else(unavailable)?;
    let view = member.agent.view();
    let lines: Vec<&Line> = view.speech.of_reply(message).collect();
    if lines.is_empty() || lines.len() > 128 {
        return Err(unavailable());
    }
    let mut paths = Vec::with_capacity(lines.len());
    for line in &lines {
        if line.state != LineState::Spoken {
            return Err(unavailable());
        }
        let Some(name) = line.clip.as_ref() else {
            return Err(unavailable());
        };
        paths.push(app.mouth.audio.join(name));
    }
    let all_kept = tokio::task::spawn_blocking(move || paths.iter().all(|path| path.is_file()))
        .await
        .unwrap_or(false);
    if !all_kept {
        return Err(unavailable());
    }
    let mut opening_cache: HashMap<u64, Option<Value>> = HashMap::new();
    let mut events = Vec::with_capacity(lines.len());
    for line in lines {
        let mut event = wire::audio_kept(&member.record, line).ok_or_else(unavailable)?;
        if !opening_cache.contains_key(&line.turn) {
            let fetched = app
                .mouth
                .opening_audio(&member.record.agent_id, line.turn)
                .await
                .ok()
                .flatten();
            opening_cache.insert(line.turn, fetched);
        }
        if let Some(Some(tag)) = opening_cache.get(&line.turn) {
            add_opening_tag(&mut event, tag);
        }
        events.push(event);
    }
    Ok(Json(json!({ "events": events })))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::io::Read;

    fn read_at(path: &FilePath, at: u64, most: usize) -> std::io::Result<Vec<u8>> {
        let file = std::fs::File::open(path)?;
        read_from_open(&file, at, most)
    }

    #[test]
    fn the_preview_store_serves_only_the_opened_regular_file_of_its_owner() {
        let dir = std::env::temp_dir().join(format!("clarp-preview-hit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("clip.mp3");
        std::fs::write(&path, b"original").unwrap();
        let owner = std::fs::metadata(&path).unwrap().uid();
        assert!(preview_hit(&dir, owner).is_none());
        assert!(preview_hit(&path, owner.wrapping_add(1)).is_none());
        let Preview::Cached(mut opened, size) = preview_hit(&path, owner).unwrap() else {
            unreachable!()
        };
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, b"replacement").unwrap();
        let link = dir.join("link.mp3");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(preview_hit(&link, owner).is_none());
        let mut original = String::new();
        opened.read_to_string(&mut original).unwrap();
        assert_eq!((size, original.as_str()), (8, "original"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn record(persona: &str, voice_id: &str) -> AgentRecord {
        AgentRecord {
            agent_id: "a1".to_string(),
            session: persona.to_lowercase(),
            persona: persona.to_string(),
            voice_id: voice_id.to_string(),
            ..AgentRecord::default()
        }
    }

    fn file(text: &str) -> Table {
        text.parse().unwrap()
    }

    /// Who says an agent's line, with these keys.
    fn pick(file: &Table, record: &AgentRecord, has_key: &dyn Fn(&str) -> bool) -> Chosen {
        chosen(&speech_view(file, has_key, None), file, speaker(record))
    }

    fn by(engines: &[(&str, &str)]) -> Chosen {
        let engines = engines.iter();
        Chosen::By(
            engines
                .map(|(provider, voice)| ((*provider).to_string(), (*voice).to_string()))
                .collect(),
        )
    }

    #[test]
    fn the_owner_chooses_who_speaks_and_the_agent_has_its_voice() {
        let all = |_: &str| true;
        let none = |_: &str| false;
        // Gemini for everyone, Cartesia after it: both, each in the persona's voice.
        let owners = file(
            "[tts]\nprovider = \"gemini\"\nfallback = \"cartesia\"\n\
             [gemini_tts]\nbackend = \"vertex\"\n\
             [gemini_tts.voices]\nMaximus = \"voice_api\"\n\
             [gemini_tts.vertex_voices]\nMaximus = \"voice_vertex\"\n\
             [cartesia.voices]\nMaximus = \"c-maximus\"\n",
        );
        let maximus = record("Maximus", "");
        assert_eq!(
            pick(&owners, &maximus, &all),
            by(&[("gemini", "voice_vertex"), ("cartesia", "c-maximus")]),
            "a voice designed at one of Google's doors is the same persona's at the other"
        );
        // The engine whose key is not there is passed over before anything is announced.
        let only_cartesia = |provider: &str| provider == "cartesia";
        assert_eq!(
            pick(&owners, &maximus, &only_cartesia),
            by(&[("cartesia", "c-maximus")])
        );
        assert_eq!(
            pick(&owners, &maximus, &none),
            Chosen::Nobody {
                why: "the gemini api_key is not configured".to_string(),
                reason: voice_profile::NOT_CONFIGURED,
                provider: "gemini".to_string(),
            }
        );
        // An agent nobody gave a voice stays silent without a word.
        let nobody = record("Stranger", "");
        assert_eq!(
            pick(&file("[tts]\nprovider = \"gemini\"\n"), &nobody, &all),
            Chosen::Nobody {
                why: "no gemini voice configured for 'Stranger'".to_string(),
                reason: voice_profile::NO_VOICE,
                provider: "gemini".to_string(),
            }
        );
        // The voice an agent was given itself is the one it speaks in.
        let stored = record("Stranger", "{\"cartesia\": \"c-own\"}");
        assert_eq!(
            pick(&file(""), &stored, &all),
            by(&[("cartesia", "c-own")]),
            "Cartesia unless the owner says otherwise"
        );
        // The owner turned speech off.
        assert_eq!(
            pick(&file("[tts]\nprovider = \"none\"\n"), &maximus, &all),
            Chosen::Silent
        );
        // An engine this Host does not have: the next one speaks, or the apps are told.
        let elsewhere = file(
            "[tts]\nprovider = \"elevenlabs\"\nfallback = \"cartesia\"\n\
             [cartesia.voices]\nMaximus = \"c-maximus\"\n",
        );
        let with_both = record("Maximus", "{\"elevenlabs\": \"e-own\"}");
        assert_eq!(
            pick(&elsewhere, &with_both, &all),
            by(&[("elevenlabs", "e-own"), ("cartesia", "c-maximus")])
        );
        let alone = file("[tts]\nprovider = \"elevenlabs\"\n");
        assert_eq!(
            pick(&alone, &with_both, &all),
            by(&[("elevenlabs", "e-own")])
        );
        // One agent moved to another engine on purpose.
        let moved = file(
            "[tts]\nprovider = \"cartesia\"\n[tts.agents.maximus]\nprovider = \"gemini\"\n\
             gemini_voice = \"Puck\"\n",
        );
        assert_eq!(pick(&moved, &maximus, &all), by(&[("gemini", "Puck")]));
        // One agent whose own entry turns speech off while the Host speaks: it is told so.
        let quiet =
            file("[tts]\nprovider = \"cartesia\"\n[tts.agents.maximus]\nprovider = \"none\"\n");
        assert_eq!(
            pick(&quiet, &maximus, &all),
            Chosen::Nobody {
                why: SPEECH_OFF.to_string(),
                reason: voice_profile::PROVIDER_OFF,
                provider: "none".to_string(),
            }
        );
    }

    #[test]
    fn clips_nobody_will_play_again_are_cleared_away() {
        let dir = std::env::temp_dir().join(format!("clarp-voice-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = 1_763_280_000_000_i64;
        let old = now - spoken::KEPT_FOR_MS - 1;
        let names = [
            said::clip_name(Some("maximus"), now - 5_000),
            said::clip_name(Some("maximus"), old),
            said::clip_name(None, now - 1_000),
        ];
        for name in &names {
            std::fs::write(dir.join(name), b"sound").unwrap();
        }
        std::fs::write(dir.join("notes.txt"), b"not a clip").unwrap();
        assert_eq!(newest_clip(&dir), u64::try_from(now - 1_000).unwrap());
        sweep(&dir, now);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        let mut kept = vec![names[0].clone(), names[2].clone(), "notes.txt".to_string()];
        kept.sort();
        assert_eq!(left, kept, "what is no clip is nobody's to clear away");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_part_of_a_file_is_read_where_it_is() {
        let path = std::env::temp_dir().join(format!("clarp-voice-read-{}", std::process::id()));
        std::fs::write(&path, b"0123456789").unwrap();
        assert_eq!(read_at(&path, 0, 4).unwrap(), b"0123");
        assert_eq!(read_at(&path, 8, 4).unwrap(), b"89");
        assert_eq!(read_at(&path, 10, 4).unwrap(), b"");
        assert_eq!(kind_of(&path), "application/octet-stream");
        assert_eq!(kind_of(FilePath::new("1__a.mp3")), "audio/mpeg");
        std::fs::remove_file(&path).unwrap();
    }
}
