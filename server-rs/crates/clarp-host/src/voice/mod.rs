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

mod catalog;
pub(crate) mod central;
mod herald;
pub(crate) mod organization;
mod port;
mod preview;
mod profile;
mod routes;
mod serve;
mod speak;
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;

pub use port::{VoiceClipsPort, routes_for};

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path as FilePath, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, header};
use clarp_kernel::herald::Herald;
use clarp_kernel::said;
use clarp_kernel::spoken::{self, Line};
use clarp_kernel::voice_profile;
use clarp_ports::clock::Clock;
use serde_json::Value;
use tokio::sync::{Semaphore, mpsc, watch};
use toml::Table;

use crate::config::Config;
use crate::fleet::{Directory, FleetHandle, Member};
use crate::hub::Hub;
use crate::owner::{self, OwnerFile};

pub use routes::routes;
pub(crate) use preview::{Audition, preview_not_modified};
pub(crate) use profile::{phrase_voices, speaker};
pub(crate) use serve::{send_open_file, speaker_of};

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
const AUDIO_IMMUTABLE_CACHE: &str = clarp_voice::herald::AUDIO_IMMUTABLE_CACHE;
/// Cache-Control header for content-addressed router phrase blobs under `/audio/phrase-*.mp3`.
const PHRASE_IMMUTABLE_CACHE: &str = clarp_voice::herald::PHRASE_IMMUTABLE_CACHE;

/// Maximum entries in the bounded `clip_id -> agent_id` lookup hint table.
const CLIP_OWNER_CAP: usize = 4096;

/// How often clips nobody will play again are cleared away.
const SWEPT_EVERY: Duration = Duration::from_secs(60 * 60);

/// How many bytes of clips are kept to be played again (`REPLAY_RETAIN_MAX_BYTES`).
const KEPT_BYTES: u64 = 256 * 1024 * 1024;

/// What is written of a line on a Host whose owner turned speech off.
const SPEECH_OFF: &str = clarp_voice::profile::SPEECH_OFF_MESSAGE;
/// What is written of a line of an agent whose words are kept from speech providers in the
/// cloud (`cloud_speech` off): every engine this Host has is one, so it is not spoken.
pub(crate) const CLOUD_SPEECH_OFF: &str = clarp_voice::profile::CLOUD_SPEECH_OFF_MESSAGE;

/// The engines that speak which are built into this Host.
pub(crate) const BUILT: [&str; 5] = clarp_voice::catalog::BUILT_PROVIDERS;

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
    org: crate::org::OrgState,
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
        Waiting { rx, counts, org: Default::default() },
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
const HERALD_FILE: &str = clarp_voice::herald::HERALD_FILE_PREFIX;

use clarp_voice::herald::OutsideClipKind as OutsideClip;

/// The one that speaks, and where its clips are.
pub struct Mouth {
    org: crate::org::OrgState,
    gateway: crate::config::GatewayConfig,
    pub(crate) central: Arc<central::Central>,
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
    clarp_voice::catalog::env_keys_mask_from(|name| {
        std::env::var(name)
            .ok()
            .is_some_and(|value| !value.trim().is_empty())
    })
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
    clarp_voice::profile::is_google_named(
        &voices.provider,
        &voices.fallback,
        voices
            .agents
            .iter()
            .map(|(_, entry)| entry.iter().map(|(k, v)| (k.as_str(), v.as_str()))),
    )
}


#[derive(Clone, Copy, PartialEq, Eq)]
enum SpeechUse {
    Turn,
    VoicePreview,
    TextPreview,
}

impl Waiting {
    pub fn with_org(mut self, org: crate::org::OrgState) -> Self {
        self.org = org;
        self
    }

    /// Starts the one that speaks, on the Host's runtime, and answers the way to its clips.
    pub fn run(self, works: Works) -> Arc<Mouth> {
        self.start(works, String::new())
    }

    pub async fn run_for_host(self, works: Works, computer: String) -> Result<Arc<Mouth>, String> {
        tokio::task::spawn_blocking(move || self.start(works, computer))
            .await
            .map_err(|_| "speech initialization failed".to_owned())
    }

    fn start(mut self, works: Works, computer: String) -> Arc<Mouth> {
        let audio = works.config.data_dir.join("audio");
        let mouth = Arc::new(Mouth {
            org: self.org,
            gateway: works.config.gateway.clone(),
            central: central::Central::open(works.config.data_dir.clone(), computer),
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
    let clips: Vec<(i64, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            // A herald's clip is a clip, under its own beginning of a name.
            let (made, _) = said::clip_named(name.strip_prefix(HERALD_FILE).unwrap_or(&name))?;
            Some((made, entry.metadata().ok()?.len(), entry.path()))
        })
        .collect();
    let meta: Vec<(i64, u64)> = clips.iter().map(|&(made, bytes, _)| (made, bytes)).collect();
    for idx in clarp_voice::herald::clip_retention_evictions(
        &meta,
        now_ms,
        spoken::KEPT_FOR_MS,
        KEPT_BYTES,
    ) {
        let _ = std::fs::remove_file(&clips[idx].2);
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
