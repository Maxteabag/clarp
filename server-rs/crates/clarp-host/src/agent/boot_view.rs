//! The view an idle agent leaves beside its log when it parks, so that the next start can
//! show it without opening the log.

use super::*;

/// Sidecar cache file written beside `log.db` when a completely idle SQLite agent parks
/// cleanly into `Dormant`, allowing subsequent Host boots to populate its authoritative
/// `View` and keep it `Dormant` without opening `log.db` or replaying its journal.
pub(super) const BOOT_VIEW_FILE: &str = "boot-view.json";
pub(super) const BOOT_VIEW_VERSION: u32 = 2;
pub(super) const LEGACY_BOOT_VIEW_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct FileSig {
    pub(super) len: u64,
    pub(super) mtime_ns: i128,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct LogStamp {
    pub(super) log: FileSig,
    pub(super) wal: Option<FileSig>,
}

pub(super) fn file_sig_from_meta(meta: &std::fs::Metadata) -> Option<FileSig> {
    let modified = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    let mtime_ns = i128::try_from(modified.as_nanos()).ok()?;
    Some(FileSig {
        len: meta.len(),
        mtime_ns,
    })
}

pub(super) fn file_sig(path: &std::path::Path) -> Option<FileSig> {
    let meta = std::fs::metadata(path).ok()?;
    file_sig_from_meta(&meta)
}

pub(super) fn log_stamp(dir: &std::path::Path) -> Option<LogStamp> {
    let log = file_sig(&dir.join("log.db"))?;
    let wal_path = dir.join("log.db-wal");
    // A 0-byte WAL file contains zero SQLite frames (SQLite creates an empty `-wal` on any
    // WAL-mode open and leaves it behind on SIGTERM). Treating 0-byte WAL identically to
    // absent prevents read-only wakes from invalidating `boot-view.json` across restarts.
    let wal = match std::fs::metadata(&wal_path) {
        Ok(meta) if meta.len() == 0 => None,
        Ok(meta) => Some(file_sig_from_meta(&meta)?),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return None,
    };
    Some(LogStamp { log, wal })
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct IdleStatusCache {
    pub(super) moved: Option<clarp_kernel::agent_moves::Mark>,
    pub(super) last: Option<Settled>,
    pub(super) interrupted_since_ms: Option<i64>,
    pub(super) waiting: Vec<TurnId>,
    pub(super) queue_depth: usize,
    pub(super) listed_queue_depth: usize,
    pub(super) paused: bool,
    pub(super) queue_revision: u64,
    pub(super) stop_generation: u64,
    pub(super) head_revision: u64,
    pub(super) backend_session: Option<String>,
    pub(super) label: String,
    pub(super) label_at_ms: Option<i64>,
    pub(super) resting: Option<clarp_kernel::agent::Rest>,
    pub(super) context_tokens: Option<u64>,
    pub(super) last_compaction: Option<clarp_kernel::compaction::LastCompaction>,
    pub(super) completed_at_ms: Option<i64>,
    pub(super) answered_by: Option<String>,
    pub(super) arrived: bool,
    pub(super) note: Option<clarp_kernel::agent::Note>,
}

impl IdleStatusCache {
    pub(super) fn from_status(status: &Status) -> Option<Self> {
        if status.live.is_some() {
            return None;
        }
        Some(Self {
            moved: status.moved.clone(),
            last: status.last.clone(),
            interrupted_since_ms: status.interrupted_since_ms,
            waiting: status.waiting.clone(),
            queue_depth: status.queue_depth,
            listed_queue_depth: status.listed_queue_depth,
            paused: status.paused,
            queue_revision: status.queue_revision,
            stop_generation: status.stop_generation,
            head_revision: status.head_revision,
            backend_session: status.backend_session.clone(),
            label: status.label.clone(),
            label_at_ms: status.label_at_ms,
            resting: status.resting,
            context_tokens: status.context_tokens,
            last_compaction: status.last_compaction.clone(),
            completed_at_ms: status.completed_at_ms,
            answered_by: status.answered_by.clone(),
            arrived: status.arrived,
            note: status.note.clone(),
        })
    }

    pub(super) fn into_status(self) -> Status {
        Status {
            moved: self.moved,
            live: None,
            last: self.last,
            interrupted_since_ms: self.interrupted_since_ms,
            waiting: self.waiting,
            queue_depth: self.queue_depth,
            listed_queue_depth: self.listed_queue_depth,
            paused: self.paused,
            queue_revision: self.queue_revision,
            stop_generation: self.stop_generation,
            head_revision: self.head_revision,
            backend_session: self.backend_session,
            label: self.label,
            label_at_ms: self.label_at_ms,
            resting: self.resting,
            context_tokens: self.context_tokens,
            last_compaction: self.last_compaction,
            completed_at_ms: self.completed_at_ms,
            answered_by: self.answered_by,
            arrived: self.arrived,
            note: self.note,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct BootViewCache {
    pub(super) version: u32,
    pub(super) stamp: LogStamp,
    pub(super) backend: String,
    pub(super) conversation_id: String,
    pub(super) cwd: String,
    pub(super) is_janitor: bool,
    pub(super) hides_coordination: bool,
    pub(super) team_activity_ms: i64,
    pub(super) last_real_message_ms: i64,
    pub(super) latest_turn_start: i64,
    pub(super) latest_turn_activity: Option<i64>,
    pub(super) status: IdleStatusCache,
    pub(super) newest: Option<Versioned>,
    pub(super) visible_previews: (Option<Versioned>, Option<Versioned>),
    pub(super) ended: Option<TurnEnd>,
    pub(super) finished: Option<Value>,
    pub(super) jobs: Vec<Job>,
    pub(super) provider_mirrors: BTreeMap<String, Option<String>>,
    pub(super) provider_bindings: Vec<(String, Option<i64>, Option<i64>)>,
    pub(super) artifacts: Vec<Artifact>,
    pub(super) goals: clarp_kernel::goals::GoalBookSnapshot,
    pub(super) media: Vec<Asset>,
    pub(super) speech: Vec<SpokenLine>,
    pub(super) owner_waits_ahead: usize,
    #[serde(default)]
    pub(super) dormant_log: Option<clarp_actor::DormantLogMeta>,
    #[serde(default)]
    pub(super) experience_quiet_since_ms: Option<i64>,
}

pub(super) struct LoadedBootView {
    pub(super) view: Arc<View>,
    pub(super) dormant_log: Option<clarp_actor::DormantLogMeta>,
    pub(super) experience_quiet_since_ms: Option<i64>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn persist_boot_view(
    dir: &std::path::Path,
    backend: &str,
    conversation_id: &str,
    cwd: &str,
    is_janitor: bool,
    hides_coordination: bool,
    view: &View,
    dormant_log: Option<clarp_actor::DormantLogMeta>,
    experience_quiet_since_ms: Option<i64>,
) {
    if view.broken.is_some()
        || view.glanced
        || view.native_goal.is_some()
        || view.stalled_since.is_some()
        || view.working.is_some()
        || view.owner_waits.steer.is_some()
        || view.owner_waits.after_turn.is_some()
        || view.owner_waits.take_over.is_some()
        || view.jobs.iter().any(|job| job.status.is_active())
        || view.speech.has_active()
        || view.books.goals.next_due().is_some()
        || view.books.artifacts.next_expiry().is_some()
        || view.books.artifacts.next_hold().is_some()
    {
        return;
    }
    let Some(status) = IdleStatusCache::from_status(&view.status) else {
        return;
    };
    let Some(stamp) = log_stamp(dir) else {
        return;
    };
    let cache = BootViewCache {
        version: BOOT_VIEW_VERSION,
        stamp: stamp.clone(),
        backend: backend.to_owned(),
        conversation_id: conversation_id.to_owned(),
        cwd: cwd.to_owned(),
        is_janitor,
        hides_coordination,
        team_activity_ms: view.team_activity_ms,
        last_real_message_ms: view.last_real_message_ms,
        latest_turn_start: view.latest_turn_start,
        latest_turn_activity: view.latest_turn_activity,
        status,
        newest: view.newest.clone(),
        visible_previews: view.visible_previews.clone(),
        ended: view.ended.clone(),
        finished: view.finished.as_deref().cloned(),
        jobs: view.jobs.clone(),
        provider_mirrors: view.provider_mirrors.clone(),
        provider_bindings: view.provider_bindings.clone(),
        artifacts: view.books.artifacts.artifacts().cloned().collect(),
        goals: view.books.goals.to_dormant_slim().to_snapshot(),
        media: view.books.media.assets().cloned().collect(),
        speech: view.speech.lines().to_vec(),
        owner_waits_ahead: view.owner_waits.ahead,
        dormant_log,
        experience_quiet_since_ms,
    };
    let Ok(bytes) = serde_json::to_vec(&cache) else {
        return;
    };
    static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{BOOT_VIEW_FILE}.tmp.{}.{seq}", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_err() {
        return;
    }
    if log_stamp(dir).as_ref() == Some(&stamp) {
        if let Err(err) = std::fs::rename(&tmp, dir.join(BOOT_VIEW_FILE)) {
            drop(err);
            if let Err(rm_err) = std::fs::remove_file(&tmp) {
                drop(rm_err);
            }
        }
    } else if let Err(rm_err) = std::fs::remove_file(&tmp) {
        drop(rm_err);
    }
}

pub(super) fn load_boot_view(setup: &Setup, now_ms: i64) -> Option<LoadedBootView> {
    let dir = &setup.profile.dir;
    let stamp = log_stamp(dir)?;
    let bytes = std::fs::read(dir.join(BOOT_VIEW_FILE)).ok()?;
    let cache: BootViewCache = serde_json::from_slice(&bytes).ok()?;
    let is_legacy_v1 = cache.version == LEGACY_BOOT_VIEW_VERSION;
    if (cache.version != BOOT_VIEW_VERSION && !is_legacy_v1)
        || cache.stamp != stamp
        || cache.backend != setup.record.backend
        || cache.conversation_id != setup.record.conversation_id
        || cache.cwd != setup.record.cwd
        || cache.is_janitor != setup.record.is_janitor
        || cache.hides_coordination != setup.profile.hides_coordination
    {
        return None;
    }
    let shown_since = now_ms - JOB_SHOWN_FOR_MS;
    let mut jobs: Vec<Job> = cache
        .jobs
        .into_iter()
        .filter(|job| job.status.is_active() || job.updated_at_ms >= shown_since)
        .collect();
    jobs.shrink_to_fit();
    let mut provider_bindings = cache.provider_bindings;
    provider_bindings.shrink_to_fit();
    let mut media = clarp_kernel::media::MediaBook::new();
    for asset in cache.media {
        media.apply_owned(asset);
    }
    media.shrink_to_fit();
    let loaded_goals = GoalBook::from_snapshot(cache.goals);
    let goals = if is_legacy_v1 {
        loaded_goals.to_dormant_slim()
    } else {
        loaded_goals
    };
    let books = Arc::new(Books {
        artifacts: clarp_kernel::artifacts::ArtifactBook::from_artifacts(cache.artifacts),
        goals,
        media: Arc::new(media),
    });
    let mut speech = SpeechBook::from_lines(cache.speech);
    speech.forget_before(now_ms - clarp_kernel::spoken::KEPT_FOR_MS);
    let speech = Arc::new(speech);
    let view = Arc::new(View {
        team_activity_ms: cache.team_activity_ms,
        last_real_message_ms: cache.last_real_message_ms,
        native_goal: None,
        latest_turn_start: cache.latest_turn_start,
        latest_turn_activity: cache.latest_turn_activity,
        stalled_since: None,
        status: cache.status.into_status(),
        newest: cache.newest,
        visible_previews: cache.visible_previews,
        working: None,
        can_leave_note: setup.profile.hides_coordination,
        ended: cache.ended,
        finished: cache.finished.map(Arc::new),
        backend: setup.backend.id(),
        jobs,
        provider_mirrors: cache.provider_mirrors,
        provider_bindings,
        books,
        speech,
        broken: None,
        owner_waits: crate::availability::OwnerWaits {
            steer: None,
            after_turn: None,
            take_over: None,
            ahead: cache.owner_waits_ahead,
        },
        glanced: false,
    });
    // Upgrade legacy v1 boot-view files in place to slim v2 so subsequent boots skip parsing
    // multi-MB historical goal histories and document bodies.
    if is_legacy_v1 {
        persist_boot_view(
            dir,
            &setup.record.backend,
            &setup.record.conversation_id,
            &setup.record.cwd,
            setup.record.is_janitor,
            setup.profile.hides_coordination,
            &view,
            cache.dormant_log.clone(),
            cache.experience_quiet_since_ms,
        );
    }
    Some(LoadedBootView {
        view,
        dormant_log: cache.dormant_log,
        experience_quiet_since_ms: cache.experience_quiet_since_ms,
    })
}

pub(super) fn count_requests_for(
    record: &AgentRecord,
    hub: &Hub,
    books: &Books,
    now: i64,
) -> usize {
    let shelf = Shelf {
        maker: Maker {
            agent_id: &record.agent_id,
            session: &record.session,
            persona: &record.persona,
        },
        artifacts: &books.artifacts,
        goals: &books.goals,
    };
    let waiting = requests::attention(&[shelf], true, false, now).len();
    hub.waiting_for_user(&record.agent_id, waiting)
}

pub(super) enum FastBoot {
    Parked,
    Miss(Box<Worker>),
    Spawn(Box<Worker>, Option<Box<Ask>>),
}
