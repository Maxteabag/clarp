//! The Clarp desktop's behaviour without a UI toolkit (ported from the Qt
//! bridge's `AppController`): one Host connection, the roster, the open
//! conversations, the selection and the commands a window issues.
//!
//! Threading: the engine lives on the UI thread. Network replies, event
//! stream signals, timers and keyring lookups arrive on other threads as
//! messages; each one calls the UI's `wake`, and the UI then calls
//! [`Engine::pump`] on its own thread, which applies them and returns what
//! changed. No toolkit type crosses into the engine.

/// A method about one chat: a chat on a peer Host (`@<server_id>/<session>`,
/// `clarp_core::all_hosts`) is that Host's engine's to answer, under its own
/// session; one whose Host is not read (any more) gets the default.
macro_rules! on_peer {
    ($self:ident . $route:ident ($($arg:expr),*), |$engine:ident, $local:ident| $body:expr) => {
        if let Some(peer) = $self.$route($($arg),*) {
            #[allow(clippy::unit_arg)]
            return peer.map(|($engine, $local)| $body).unwrap_or_default();
        }
    };
}

mod avatars;
mod peers;
pub mod blocks;
mod composer;
mod connection;
mod chat_view;
mod coordination;
mod dashboards;
pub mod lanes;
mod form_events;
pub use form_events::{FormEventStore, FormEvents};
mod voice;
mod narrator;
mod outage;
mod host_status;
pub mod host_down;
mod intentions;
pub mod lifecycle;
mod live;
mod queue;
mod send_while_working;
mod stop;
mod stories;
mod turn_retry;
pub use turn_retry::RetryState;
mod notifications;
pub use notifications::Popup;
pub mod search;
mod panels;
pub mod profile;
pub mod publications;
pub mod roster_freshness;
mod roster_rows;
mod teams;
pub mod transit;
mod updates;
pub use updates::{StatusTone, TranscriptImageReply, TranscriptImageRequest};
mod viewport;
mod artifact_summary;
mod render_spec;
pub use render_spec::{FormState, FormView};
pub use artifact_summary::Hydration;
pub mod workspace;
mod conversations;
mod replies;
mod sse;
mod state;
mod sync;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use clarp_core::conversation::Conversation;
use clarp_core::features::DesktopFeatureRegistry;
use clarp_core::json::Object;
use clarp_core::protocol::{Agent, display_name};
use clarp_core::roster::Roster;
use clarp_core::settings::{Settings, normalized_base_url};
use clarp_net::{ApiClient, ApiReply, SseClient, SseSignal};
use serde_json::Value;

/// A send not confirmed by `/log` within this window is marked failed.
pub const DELIVERY_TIMEOUT: Duration = Duration::from_millis(20_000);
/// Set once this desktop has played an agent's clip: speech is set up here,
/// so a later "not spoken" failure is worth saying.
pub const SPEECH_HEARD: &str = "audio/speechHeard";
/// Snapshots are coalesced to at most one per interval.
pub const SNAPSHOT_MIN_INTERVAL: Duration = Duration::from_millis(700);
/// Host feature advertising `GET /agents/snapshot?include_archived=false` and `GET /agents/archived`.
const SNAPSHOT_WITHOUT_ARCHIVED_FEATURE: &str = "snapshot_without_archived";
const SNAPSHOT_PATH: &str = "/agents/snapshot";
const SNAPSHOT_ACTIVE_ONLY_PATH: &str = "/agents/snapshot?include_archived=false";
/// Page size for lazy `GET /agents/archived` reads.
const ARCHIVED_PAGE_LIMIT: usize = 100;
/// Maximum number of inactive (not shown in any open pane) full conversations
/// retained in memory; older inactive chats are evicted and re-hydrate cleanly
/// from the transcript cache or Host when revisited.
pub const MAX_INACTIVE_CONVERSATIONS: usize = 12;
/// Tighter inactive conversation cap applied when the window is hidden or
/// occluded to release heap memory while idle.
const HIDDEN_INACTIVE_CONVERSATIONS: usize = 4;

/// What a pump changed, for the UI to refresh.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::large_enum_variant)]
pub enum Change {
    Connection,
    /// A Host stopped or started answering, or its panel's line changed
    /// (`host_down`).
    HostDown,
    /// Original peer URL whose submitted repair has committed.
    PeerRepaired(String),
    ServerInfo,
    /// The saved Hosts changed (`clarp_core::hosts`).
    Hosts,
    Roster,
    /// Archived agents changed.
    Archive,
    /// Agent-to-agent rooms changed (list or unread).
    Rooms,
    Selection,
    /// A conversation's rows or state changed.
    Conversation(String),
    /// A chat's live items, status line or turn changed.
    Live(String),
    Sending,
    Error,
    /// A preference (mute, theme, …) changed.
    Preferences,
    /// The pane layout, the active pane or the save warning changed.
    Panes,
    /// Tool explanations, the narrator's status, level or switch changed:
    /// transcripts present again.
    Narrator,
    /// Voice clips to play (announced, or recovered for the open chat).
    Clips(Vec<Object>),
    /// Speech should stop (a message was sent).
    Silence,
    /// The Host or token changed: `endpoint()` says where audio goes.
    Endpoint,
    /// Diagnostics, speech to text or the voice providers changed.
    HostStatus,
    /// A chat's composer attachments changed.
    Composer(String),
    /// Something for the user the desktop may pop up (`notifications.rs`).
    Notification(Popup),
    /// A read scoped to the UI chat key, originating Host and matching alerts.
    NotificationRead(String, String, clarp_core::notify_events::ReadTarget),
    /// The Host's notification settings changed (or whether it has them).
    NotificationSettings,
    /// Launch data changed: the model catalog, idle contacts, launch
    /// defaults, paths, past sessions, assignment contacts or the
    /// starting contact.
    Launch,
    /// The Host's contact pool had no one free to start.
    LaunchPoolEmpty,
    /// A create, rename, release or other agent setting succeeded (Qt
    /// `agentMutationSucceeded`), for this session.
    AgentMutated(String),
    /// This chat's turn queue changed (items, paused, loading or error).
    Queue(String),
    /// The UI should offer contact assignment for a chat.
    AssignmentRequested { session: String, automatic: bool },
    /// A contact was assigned to this chat.
    AssignmentSucceeded(String),
    /// Attention items, background jobs, artifacts, their loading, error or
    /// pending actions changed.
    Updates,
    /// The background job tracker changed (`agent_processes`).
    Processes,
    /// The team list, the selected team, its messages, loading or error.
    Teams,
    /// Tracked intentions, projected activity, filters, or mutation status changed.
    Intentions,
    /// Custom Host dashboards, active spec/HTML payload, or action status changed.
    Dashboards,
    /// The profile's plan, heartbeat, prompts, loading or error.
    Profile,
    Voices,
    /// A chat's media list or a cached image changed.
    Media,
    /// An agent's publications (`publications`), their state or a cached
    /// image of theirs changed.
    Publications,
    Orchestrator,
    /// An agent portrait arrived (`avatar_source`).
    Avatars,
    /// Message search's cached chats were read (`search_messages`).
    Search,
    /// The roster became fresh, refreshing or stale (`roster_freshness`).
    RosterFreshness,
    /// A chat's Stop line changed (`stop_notice`).
    Stopped(String),
}

enum Message {
    Reply(ApiReply),
    Sse(SseSignal),
    Credential { base: String, token: String },
    SnapshotDue,
    /// The back-off after a failed snapshot is over (its token).
    SnapshotRetryDue(u64),
    RoomsDue(u64),
    DeliveryDue { client_id: String, token: u64 },
    DraftsDue(u64),
    PanesWritten(clarp_core::panes::WriteResult),
    Narrator(narrator::NarratorTimer),
    CredentialStored { base: String, result: Result<(), String> },
    CredentialRemoved { base: String, result: Result<(), String> },
    /// Look again for a created session the roster did not show yet.
    CreatedAgentDue(String),
    UpdatesDue,
    /// One Updates list's trailing reload is due.
    UpdatesFeedDue(updates::Feed),
    /// Coalesced SSE refresh for `/intentions` is due.
    IntentionsDue,
    /// Portraits rounded and written (or not) off the UI thread.
    PortraitsCached(Vec<avatars::Cached>),
    /// A chat's transcript is due to be cached.
    CacheSaveDue(String),
    /// Every cached chat, read for message search off the UI thread.
    SearchCache(Result<Vec<(String, Vec<clarp_core::protocol::Message>)>, String>),
    /// A form's queued events are due to be sent.
    FormEventsDue { key: String, token: u64 },
    /// A saved Host's device token, looked up for reading it as a peer.
    PeerCredential { base: String, token: String, generation: u64 },
    /// Peers that could not be reached are tried again.
    PeersDue(u64),
    /// The quiet time after the Host stopped answering is over (its epoch).
    OutageGraceDue(u64),
    /// `/server-info` is asked again after a failure on the way (its try).
    ServerInfoRetryDue(u64),
    /// A chat's `/log` is read again after a failure on the way (its token).
    LogRetryDue { session: String, token: u64 },
    /// A catch-up round's `/live` is read again (the round's generation).
    LiveRetryDue { session: String, generation: u64 },
    /// A Host out of reach is probed again (`host_down`).
    HostProbeDue { url: String, generation: u64 },
    HostProbed { url: String, generation: u64, probe: clarp_net::probe::Probe },
    /// `Back online` has shown long enough.
    HostBackOnlineDue { url: String, generation: u64 },
}

pub struct Config {
    pub base_url: String,
    /// Empty: look the device credential up in the keyring, then fall back
    /// to the local admin token for a loopback Host.
    pub token: String,
    pub settings: Settings,
    /// Where the pane layout is saved; None keeps it in memory.
    pub workspace_store: Option<std::path::PathBuf>,
    /// Device tokens may be read from and kept in the Secret Service.
    pub keyring: bool,
    /// Where chats are cached between runs; None keeps nothing.
    pub transcript_cache: Option<std::path::PathBuf>,
    /// Where HTML forms' events wait for the Host; None logs none.
    pub form_events: Option<std::path::PathBuf>,
}

impl Config {
    /// From the environment, like the desktop: `CLARP_BASE_URL`,
    /// `CLARP_TOKEN`, else the saved Host and a keyring lookup.
    pub fn from_env(settings: Settings) -> Self {
        let saved = settings.string("connection/baseUrl", "http://127.0.0.1:7682");
        let base_url = normalized_base_url(&std::env::var("CLARP_BASE_URL").unwrap_or(saved));
        let token = std::env::var("CLARP_TOKEN").unwrap_or_default();
        let keyring = std::env::var("CLARP_KEYRING").map_or(true, |v| v != "off");
        Self { base_url, token, settings, workspace_store: workspace::default_store_path(), keyring, transcript_cache: default_transcript_cache(), form_events: form_events::default_root() }
    }
}

/// `CLARP_TRANSCRIPT_CACHE` (`off` for none), else the user's cache dir.
fn default_transcript_cache() -> Option<std::path::PathBuf> {
    match std::env::var("CLARP_TRANSCRIPT_CACHE") {
        Ok(value) if value == "off" => None,
        Ok(value) if !value.is_empty() => Some(value.into()),
        _ => clarp_core::dirs::cache_home().map(|cache| cache.join("clarp").join("transcripts")),
    }
}

/// A chat's cache write waits this long after its last write.
pub const TRANSCRIPT_SAVE_COOLDOWN: Duration = Duration::from_secs(2);
/// While its agent is busy a chat's write is put off by this much.
const TRANSCRIPT_SAVE_BUSY_RETRY: Duration = Duration::from_secs(2);

pub(crate) struct CachedPresentation {
    conv_version: u64,
    activity_mode: i32,
    show_when_ready: bool,
    visit_started: chrono::DateTime<chrono::Utc>,
    expanded: HashSet<String>,
    observed_live: HashSet<String>,
    explaining: bool,
    narrator_revision: u64,
    lang: &'static str,
    hide: HashSet<String>,
    strip: HashSet<String>,
    pub(crate) rows: Vec<clarp_core::presentation::PresentedRow>,
}

impl CachedPresentation {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        conv_version: u64,
        settings: &clarp_core::presentation::Settings,
        explaining: bool,
        narrator_revision: u64,
        lang: &'static str,
        hide: &HashSet<String>,
        strip: &HashSet<String>,
        rows: Vec<clarp_core::presentation::PresentedRow>,
    ) -> Self {
        Self {
            conv_version,
            activity_mode: settings.activity_mode,
            show_when_ready: settings.show_when_ready,
            visit_started: settings.visit_started,
            expanded: settings.expanded.clone(),
            observed_live: settings.observed_live.clone(),
            explaining,
            narrator_revision,
            lang,
            hide: hide.clone(),
            strip: strip.clone(),
            rows,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn matches(
        &self,
        conv_version: u64,
        settings: &clarp_core::presentation::Settings,
        explaining: bool,
        narrator_revision: u64,
        lang: &'static str,
        hide: &HashSet<String>,
        strip: &HashSet<String>,
    ) -> bool {
        self.conv_version == conv_version
            && self.activity_mode == settings.activity_mode
            && self.show_when_ready == settings.show_when_ready
            && self.visit_started == settings.visit_started
            && self.explaining == explaining
            && self.narrator_revision == narrator_revision
            && self.lang == lang
            && self.expanded == settings.expanded
            && self.observed_live == settings.observed_live
            && self.hide == *hide
            && self.strip == *strip
    }
}

pub struct Engine {
    base_url: String,
    token: String,
    settings: Settings,
    runtime: Arc<tokio::runtime::Runtime>,
    sender: Sender<Message>,
    receiver: Receiver<Message>,
    wake: Arc<dyn Fn() + Send + Sync>,
    api: ApiClient,
    sse: SseClient,
    changes: Vec<Change>,

    connected: bool,
    connecting: bool,
    connection_state: String,
    /// Bumped each time this Host's connection turns live: media that failed
    /// while it was out of reach is asked for again after it.
    live_epoch: u64,
    error: String,
    error_is_transport: bool,
    /// The Host out of reach for a moment (`outage.rs`).
    outage: outage::OutageState,
    server_name: String,
    server_version: String,
    server_contract: Option<u32>,
    server_info_loaded: bool,
    host_modules: clarp_core::modules::HostModuleManifest,
    features: DesktopFeatureRegistry,

    roster: Roster,
    archived: Roster,
    /// Host supports `?include_archived=false` on `/agents/snapshot` and lazy `GET /agents/archived`.
    snapshot_without_archived: bool,
    /// True once a real `200 OK` snapshot from this Host has been applied.
    snapshot_applied: bool,
    /// Count of `/agents/snapshot` refreshes satisfied by HTTP 304 Not Modified.
    snapshot_not_modified_count: u64,
    stall_feature_offered: bool,
    availability_feature_offered: bool,
    /// Total archived agents reported by active-only snapshots / `/agents/archived`.
    archived_count: Option<usize>,
    /// True while the user has an Archived view open (triggers lazy refresh when dirty).
    archived_open: bool,
    archived_loaded: bool,
    archived_loading: bool,
    archived_dirty: bool,
    archived_generation: u64,
    archived_next_cursor: Option<String>,
    archived_raw: Vec<Value>,
    rooms: Vec<Value>,
    rooms_in_flight: bool,
    rooms_dirty: bool,
    /// The Host answered 404 to `/agent-conversations`: it has no pair rooms,
    /// so it is not asked again until the desktop connects anew.
    rooms_unsupported: bool,
    rooms_refresh: u64,
    selected: String,
    waiting_for_session_choice: bool,
    conversations: HashMap<String, Conversation>,
    /// Visited sessions ordered oldest (front) to most recently accessed (back)
    /// for bounding inactive conversation memory.
    conversation_lru: VecDeque<String>,
    muted: bool,
    presentation: clarp_core::presentation::Settings,
    presentation_cache: HashMap<String, CachedPresentation>,
    roster_loaded: bool,
    roster_saved: bool,

    snapshot_generation: u64,
    snapshot_in_flight: bool,
    snapshot_dirty: bool,
    snapshot_scheduled: bool,
    snapshot_last: Option<Instant>,
    /// A retry after a failed snapshot is waiting: its token (0: none).
    /// While it waits, roster events only mark the roster dirty.
    snapshot_retry: u64,
    snapshot_retry_counter: u64,
    snapshot_timeout: Duration,
    freshness: roster_freshness::Freshness,
    log_in_flight: HashSet<String>,
    /// Chats shown from their cached copy: once caught up, the Host's tail
    /// checks their order (`Conversation::adopt_tail_order`).
    order_check: HashSet<String>,
    // Chats just opened from a cached copy, until their first delta: one
    // over a page behind is replaced by the latest page, not walked forward.
    catching_up: HashSet<String>,
    pending_log_mode: HashMap<String, String>,
    coordination: coordination::Coordination,
    lanes: lanes::Lanes,
    transits: transit::Transits,
    chat_view: chat_view::ChatView,
    /// One agent's change patched or read alone (issue 841).
    roster_rows: roster_rows::RosterRows,
    transcript_cache: Option<clarp_core::transcript_cache::TranscriptCache>,
    /// Chats with a cache write scheduled, when each was last written, and the
    /// durable conversation version last queued for persistence.
    cache_save_due: HashSet<String>,
    cache_saved_at: HashMap<String, Instant>,
    cache_saved_version: HashMap<String, u64>,
    deliveries: HashMap<String, (String, u64)>,
    /// The chat each /send in flight belongs to and how many POSTs for that
    /// client id are still unanswered. Outlives the delivery timer: a late
    /// answer still belongs to the chat that sent it, never the selection.
    send_owners: HashMap<String, (String, u32)>,
    delivery_counter: u64,
    sending: bool,
    /// In-flight `/message-tool-details` requests: tag → (session, message).
    tool_detail_requests: HashMap<String, (String, String)>,
    /// Drafts not yet written to settings (see `composer.rs`).
    pending_drafts: HashMap<String, String>,
    draft_flush_token: u64,
    draft_flush_scheduled: bool,
    draft_flush_deadline: Option<std::time::Instant>,
    /// Single-entry cache of `(base_url, session, draft_key)` to skip repeated SHA-256 while typing.
    last_draft_key: Option<(String, String, String)>,
    /// In-flight `/upload`s: tag → the pending attachment.
    pending_uploads: HashMap<String, Object>,
    panes: workspace::Panes,
    /// The restored layout's active chat, opened once the roster has it.
    restored_session: String,
    restored_from_cache: bool,
    host_status: host_status::HostStatus,
    keyring: bool,
    has_stored_credential: bool,
    /// Optional requests whose failure was already logged once.
    quiet_failures: HashSet<String>,
    stops: stop::Stops,
    retries: turn_retry::Retries,
    notifications: notifications::Notifications,
    /// Chats whose "not spoken" banner showed since their voice last worked:
    /// it shows once per chat, not after every reply.
    voice_errors_shown: HashSet<String>,
    /// The request whose failure the error shows (empty for other errors).
    error_source: String,
    narrator: std::cell::RefCell<clarp_core::narrator::Narrator>,

    // lifecycle
    launch: lifecycle::Launch,
    queue: queue::TurnQueue,
    send_while_working: send_while_working::SendWhileWorking,

    // panels
    updates: updates::Updates,
    stories: stories::Stories,
    artifact_summary: artifact_summary::ArtifactSummary,
    render_specs: render_spec::RenderSpecs,
    teams: teams::Teams,
    intentions: intentions::Intentions,
    dashboards: dashboards::Dashboards,
    profile: profile::Profile,
    publications: publications::Publications,
    avatars: avatars::Avatars,
    /// Hosts that do not answer, per Host (`host_down`).
    host_down: host_down::HostDown,
    live: live::Live,
    form_events: FormEventStore,
    form_events_supported: bool,
    form_event_token: u64,
    /// The Host's `server_id` from `/server-info`.
    server_id: String,
    search: search::SearchState,
    /// The other paired Hosts read while "Chats from all paired Hosts" is
    /// on (`peers.rs`); never on a peer itself.
    peers: peers::Peers,
    /// This engine reads a peer Host for the primary one: it never picks a
    /// chat by itself and keeps no settings of its own.
    peer: bool,
    repair_identity: Option<String>,
    /// What the transcript cache files this Host's chats under: its URL,
    /// or for a peer whose server id is known, that id.
    cache_key: String,
}

impl Engine {
    /// `wake` is called from any thread whenever there is something to
    /// [`pump`](Self::pump); it must only schedule the pump on the UI thread.
    pub fn new(config: Config, wake: impl Fn() + Send + Sync + 'static) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("clarp-engine")
            .enable_all()
            .build()
            .map_err(|e| format!("cannot start the network runtime: {e}"))?;
        let engine = Self::build(config, Arc::new(runtime), Arc::new(wake));
        Ok(engine)
    }

    /// An engine on `runtime`, waking the UI with `wake` (a peer shares the
    /// primary's).
    pub(crate) fn build(config: Config, runtime: Arc<tokio::runtime::Runtime>, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (sender, receiver) = channel();
        let post = |sender: Sender<Message>, wake: Arc<dyn Fn() + Send + Sync>| {
            move |message: Message| {
                if sender.send(message).is_ok() {
                    wake();
                }
            }
        };
        let reply_post = post(sender.clone(), wake.clone());
        let api = ApiClient::new(runtime.handle().clone(), move |reply| reply_post(Message::Reply(reply)));
        let sse_post = post(sender.clone(), wake.clone());
        let sse = SseClient::new(runtime.handle().clone(), clarp_core::endpoint::SseTiming::default(), move |signal| {
            sse_post(Message::Sse(signal))
        });
        let muted = config.settings.boolean("audio/muted", false);
        let workspace_store = config.workspace_store.clone();
        let keyring = config.keyring;
        let narrator = narrator::new(&config.settings);
        let tools_visible = config.settings.boolean("conversation/toolsVisible", false);
        let presentation = clarp_core::presentation::Settings {
            show_when_ready: config.settings.boolean("conversation/showWhenReady", false),
            activity_mode: config
                .settings
                .integer("conversation/activityDisplayMode", i64::from(tools_visible))
                .clamp(0, i64::from(clarp_core::presentation::HIDE_WHEN_DONE)) as i32,
            ..clarp_core::presentation::Settings::default()
        };
        // lifecycle
        let launch = lifecycle::Launch::new(&config.settings);
        let stories = stories::Stories::for_settings_path(config.settings.path());
        let mut roster = Roster::default();
        roster.suppress_ops();
        let mut archived = Roster::archived();
        archived.suppress_ops();
        let mut engine = Self {
            cache_key: normalized_base_url(&config.base_url),
            peers: Default::default(),
            peer: false,
            repair_identity: None,
            base_url: normalized_base_url(&config.base_url),
            token: config.token,
            settings: config.settings,
            runtime,
            sender,
            receiver,
            wake,
            api,
            sse,
            changes: Vec::new(),
            connected: false,
            connecting: false,
            connection_state: "offline".into(),
            live_epoch: 0,
            error: String::new(),
            error_is_transport: false,
            outage: Default::default(),
            server_name: String::new(),
            server_version: String::new(),
            server_contract: None,
            server_info_loaded: false,
            host_modules: clarp_core::modules::HostModuleManifest::default(),
            features: DesktopFeatureRegistry::from_catalog(),
            roster,
            archived,
            snapshot_without_archived: false,
            snapshot_applied: false,
            snapshot_not_modified_count: 0,
            stall_feature_offered: false,
            availability_feature_offered: false,
            archived_count: None,
            archived_open: false,
            archived_loaded: false,
            archived_loading: false,
            archived_dirty: false,
            archived_generation: 0,
            archived_next_cursor: None,
            archived_raw: Vec::new(),
            rooms: Vec::new(),
            rooms_in_flight: false,
            rooms_dirty: false,
            rooms_unsupported: false,
            rooms_refresh: 0,
            selected: String::new(),
            waiting_for_session_choice: false,
            conversations: HashMap::new(),
            conversation_lru: VecDeque::new(),
            muted,
            presentation,
            presentation_cache: HashMap::new(),
            roster_loaded: false,
            roster_saved: false,
            snapshot_generation: 0,
            snapshot_in_flight: false,
            snapshot_dirty: false,
            snapshot_scheduled: false,
            snapshot_last: None,
            snapshot_retry: 0,
            snapshot_retry_counter: 0,
            snapshot_timeout: roster_freshness::snapshot_timeout(),
            freshness: Default::default(),
            log_in_flight: HashSet::new(),
            order_check: HashSet::new(),
            catching_up: HashSet::new(),
            pending_log_mode: HashMap::new(),
            coordination: coordination::Coordination::default(),
            lanes: lanes::Lanes::default(),
            transits: transit::Transits::default(),
            chat_view: chat_view::ChatView::default(),
            roster_rows: roster_rows::RosterRows::default(),
            transcript_cache: config.transcript_cache.clone().map(clarp_core::transcript_cache::TranscriptCache::new),
            cache_save_due: HashSet::new(),
            cache_saved_at: HashMap::new(),
            cache_saved_version: HashMap::new(),
            tool_detail_requests: HashMap::new(),
            pending_drafts: HashMap::new(),
            draft_flush_token: 0,
            draft_flush_scheduled: false,
            draft_flush_deadline: None,
            last_draft_key: None,
            pending_uploads: HashMap::new(),
            restored_session: String::new(),
            restored_from_cache: false,
            host_status: host_status::HostStatus::default(),
            keyring,
            has_stored_credential: false,
            quiet_failures: HashSet::new(),
            stops: stop::Stops::default(),
            retries: turn_retry::Retries::default(),
            notifications: notifications::Notifications::default(),
            voice_errors_shown: HashSet::new(),
            error_source: String::new(),
            narrator,
            panes: workspace::Panes::new(workspace_store),
            deliveries: HashMap::new(),
            send_owners: HashMap::new(),
            delivery_counter: 0,
            sending: false,

            // lifecycle
            launch,
            queue: queue::TurnQueue::default(),
            send_while_working: send_while_working::SendWhileWorking::default(),
            // panels
            updates: Default::default(),
            stories,
            artifact_summary: Default::default(),
            render_specs: Default::default(),
            teams: Default::default(),
            intentions: Default::default(),
            dashboards: Default::default(),
            profile: Default::default(),
            publications: Default::default(),
            avatars: Default::default(),
            host_down: Default::default(),
            live: Default::default(),
            form_events: form_events::store(config.form_events.clone()),
            form_events_supported: false,
            form_event_token: 0,
            server_id: String::new(),
            search: Default::default(),
        };
        engine.reconcile_features();
        engine
    }

    fn after(&self, delay: Duration, message: Message) {
        let (sender, wake) = (self.sender.clone(), self.wake.clone());
        self.runtime.spawn(async move {
            tokio::time::sleep(delay).await;
            if sender.send(message).is_ok() {
                wake();
            }
        });
    }

    /// Applies everything that arrived since the last pump.
    pub fn pump(&mut self) -> Vec<Change> {
        while let Ok(message) = self.receiver.try_recv() {
            match message {
                Message::Reply(reply) => self.handle_reply(reply),
                Message::Sse(signal) => self.handle_sse(signal),
                Message::Credential { base, token } => self.credential_looked_up(&base, token),
                Message::RoomsDue(generation) => {
                    if generation == self.rooms_refresh {
                        self.load_agent_conversations();
                    }
                }
                Message::SnapshotDue => {
                    self.snapshot_scheduled = false;
                    if self.connection_state != "pairing" {
                        if (!self.connected && self.outage_active())
                            || (self.outage_active() && self.viewport_streaming() && self.live.viewport.stream_id.is_none())
                        {
                            self.snapshot_dirty = true;
                        } else {
                            self.request_snapshot();
                        }
                    }
                }
                Message::SnapshotRetryDue(token) => self.snapshot_retry_due(token),
                Message::DeliveryDue { client_id, token } => self.delivery_timed_out(&client_id, token),
                Message::DraftsDue(token) => self.drafts_due(token),
                Message::PanesWritten(result) => self.panes_written(result),
                Message::Narrator(timer) => self.narrator_due(timer),
                Message::CredentialStored { base, result } => self.credential_stored(&base, result),
                Message::CredentialRemoved { base, result } => self.credential_removed(&base, result),
                Message::CreatedAgentDue(session) => self.created_agent_due(&session),
                Message::UpdatesDue => self.updates_due(),
                Message::UpdatesFeedDue(feed) => self.updates_feed_due(feed),
                Message::IntentionsDue => self.intentions_due(),
                Message::PortraitsCached(cached) => cached.into_iter().for_each(|c| self.portrait_cached(c)),
                Message::CacheSaveDue(session) => self.cache_save_due(&session),
                Message::SearchCache(chats) => self.search_cache_read(chats),
                Message::FormEventsDue { key, token } => self.form_events_due(&key, token),
                Message::PeerCredential { base, token, generation } => self.peer_credential(&base, token, generation),
                Message::PeersDue(generation) => self.peers_due(generation),
                Message::OutageGraceDue(epoch) => self.outage_grace_due(epoch),
                Message::ServerInfoRetryDue(attempt) => self.server_info_retry_due(attempt),
                Message::LogRetryDue { session, token } => self.log_retry_due(&session, token),
                Message::LiveRetryDue { session, generation } => self.live_retry_due(&session, generation),
                Message::HostProbeDue { url, generation } => self.host_probe_due(&url, generation),
                Message::HostProbed { url, generation, probe } => self.host_probed(&url, generation, probe),
                Message::HostBackOnlineDue { url, generation } => self.host_back_online_due(&url, generation),
            }
        }
        // What the Host said of a chat's view (#702): the primary keeps it.
        if !self.peer {
            let outcomes = self.take_chat_view_outcomes();
            self.settle_chat_views(outcomes);
        }
        // What the panes show, told to the Host once per pump (#905).
        self.sync_viewport();
        self.pump_peers();
        self.watch_hosts();
        let changes = std::mem::take(&mut self.changes);
        dedup_changes(changes)
    }

}

impl Engine {
    /// Writes what waits in memory (drafts, the pane layout) and stops the
    /// event stream; for a window that exits without dropping the engine.
    pub fn shutdown(&mut self) {
        self.sse.stop();
        self.flush_drafts();
        self.flush_panes();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.sse.stop();
        self.flush_drafts();
        self.flush_panes();
    }
}

/// The name a roster row shows.
pub fn agent_name(agent: &Agent) -> &str {
    display_name(agent)
}

#[inline]
fn take_bit(mask: &mut u64, bit: u32) -> bool {
    let flag = 1u64 << bit;
    let fresh = (*mask & flag) == 0;
    *mask |= flag;
    fresh
}

/// Deduplicates a pump's changes while preserving order and keeping every
/// `Change::Notification`, without `Debug`-formatting every variant.
fn dedup_changes(mut changes: Vec<Change>) -> Vec<Change> {
    if changes.len() <= 1 {
        return changes;
    }
    let mut unit_mask: u64 = 0;
    let mut keyed: HashSet<(u8, String)> = HashSet::new();
    let mut out: Vec<Change> = Vec::with_capacity(changes.len());
    for change in changes.drain(..) {
        let keep = match &change {
            Change::Notification(_) => true,
            Change::Connection => take_bit(&mut unit_mask, 0),
            Change::HostDown => take_bit(&mut unit_mask, 1),
            Change::ServerInfo => take_bit(&mut unit_mask, 2),
            Change::Hosts => take_bit(&mut unit_mask, 3),
            Change::Roster => take_bit(&mut unit_mask, 4),
            Change::Archive => take_bit(&mut unit_mask, 5),
            Change::Rooms => take_bit(&mut unit_mask, 6),
            Change::Selection => take_bit(&mut unit_mask, 7),
            Change::Sending => take_bit(&mut unit_mask, 8),
            Change::Error => take_bit(&mut unit_mask, 9),
            Change::Preferences => take_bit(&mut unit_mask, 10),
            Change::Panes => take_bit(&mut unit_mask, 11),
            Change::Narrator => take_bit(&mut unit_mask, 12),
            Change::Silence => take_bit(&mut unit_mask, 13),
            Change::Endpoint => take_bit(&mut unit_mask, 14),
            Change::HostStatus => take_bit(&mut unit_mask, 15),
            Change::NotificationSettings => take_bit(&mut unit_mask, 16),
            Change::Launch => take_bit(&mut unit_mask, 17),
            Change::LaunchPoolEmpty => take_bit(&mut unit_mask, 18),
            Change::Updates => take_bit(&mut unit_mask, 19),
            Change::Processes => take_bit(&mut unit_mask, 20),
            Change::Teams => take_bit(&mut unit_mask, 21),
            Change::Intentions => take_bit(&mut unit_mask, 30),
            Change::Dashboards => take_bit(&mut unit_mask, 31),
            Change::Profile => take_bit(&mut unit_mask, 22),
            Change::Voices => take_bit(&mut unit_mask, 23),
            Change::Media => take_bit(&mut unit_mask, 24),
            Change::Publications => take_bit(&mut unit_mask, 25),
            Change::Orchestrator => take_bit(&mut unit_mask, 26),
            Change::Avatars => take_bit(&mut unit_mask, 27),
            Change::Search => take_bit(&mut unit_mask, 28),
            Change::RosterFreshness => take_bit(&mut unit_mask, 29),
            Change::PeerRepaired(s) => keyed.insert((0, s.clone())),
            Change::Conversation(s) => keyed.insert((1, s.clone())),
            Change::Live(s) => keyed.insert((2, s.clone())),
            Change::Composer(s) => keyed.insert((3, s.clone())),
            Change::AgentMutated(s) => keyed.insert((4, s.clone())),
            Change::Queue(s) => keyed.insert((5, s.clone())),
            Change::AssignmentSucceeded(s) => keyed.insert((6, s.clone())),
            Change::Stopped(s) => keyed.insert((7, s.clone())),
            Change::AssignmentRequested { session, automatic } => {
                keyed.insert((if *automatic { 8 } else { 9 }, session.clone()))
            }
            Change::NotificationRead(..) | Change::Clips(_) => !out.iter().any(|prev| prev == &change),
        };
        if keep {
            out.push(change);
        }
    }
    out
}
