use std::sync::{Arc, Mutex, PoisonError};

/// How many event numbers a run reserves on disk at a time.
pub(super) const BLOCK: u64 = 1 << 20;

/// The numbers this Host's events may have, reserved on disk before any of them is given out
/// (issue 935). The file says the end of the last reservation; a run starts at or above it, and
/// gives out no number at or above its own reservation's end before that end is on disk. So no
/// run gives out a number an earlier run may have given out, whether that run stopped, failed to
/// write at its stop, or crashed: a client resuming from an earlier run's number is always told
/// that it missed something. The next block is reserved in the background when half of this one is
/// used; a publish waits for the disk only where a block runs out before that is done.
///
/// Where the disk refuses a reservation, the guarantee lapses, and that is said once: numbers go
/// on being given out above the last reservation on disk, unreserved, so that the apps go on
/// hearing of changes, and a later run that follows a crash may give out some of them again. No
/// publish then touches the disk: the reservation is tried again in the background, at most every
/// 30 seconds, and the guarantee holds again once one is on disk above the numbers given out.
pub struct Reserved {
    pub(super) path: std::path::PathBuf,
    pub(super) block: u64,
    /// The end of what is on disk: no number at or above it has been given out.
    end: std::sync::atomic::AtomicU64,
    /// One write at a time.
    writing: Mutex<()>,
    /// A reservation ahead is being written.
    ahead: std::sync::atomic::AtomicBool,
    /// The disk refused a reservation: said once.
    pub(super) refused: std::sync::atomic::AtomicBool,
    /// The last reservation was refused: numbers are being given out unreserved.
    pub(super) lapsed: std::sync::atomic::AtomicBool,
    /// When the reservation was last tried again while lapsed.
    tried: Mutex<Option<std::time::Instant>>,
    /// How many times a reservation was written or tried: what a test of the lapse counts.
    pub(super) attempts: std::sync::atomic::AtomicU64,
    /// The file is there and cannot be read: the floor is unknown, and the file is kept as it
    /// is: nothing is written over it, for the end it holds may be above anything this run knows.
    pub(super) unknown: std::sync::atomic::AtomicBool,
}

/// How often a lapsed reservation is tried again, in the background.
const RETRY_LAPSED: std::time::Duration = std::time::Duration::from_secs(30);

impl Reserved {
    pub(super) fn new(path: std::path::PathBuf, block: u64) -> Self {
        Self {
            path,
            block,
            end: std::sync::atomic::AtomicU64::new(0),
            writing: Mutex::new(()),
            ahead: std::sync::atomic::AtomicBool::new(false),
            refused: std::sync::atomic::AtomicBool::new(false),
            lapsed: std::sync::atomic::AtomicBool::new(false),
            tried: Mutex::new(None),
            attempts: std::sync::atomic::AtomicU64::new(0),
            unknown: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The end of the last reservation any run made: 0 where no file is there, and an error where
    /// one is and cannot be read as a whole reservation (its digits and the newline after them, so
    /// that a file cut short is never taken for a lower end).
    pub(super) fn read(&self) -> Result<u64, String> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(why) if why.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(why) => return Err(why.to_string()),
        };
        text.strip_suffix('\n')
            .filter(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|digits| digits.parse().ok())
            .ok_or_else(|| "it holds no whole reservation".to_string())
    }

    /// Makes `end` the reservation on disk, if it is not already: written beside, flushed,
    /// renamed over, and the folder flushed, so that a crash leaves the old end or the new one.
    pub(super) fn reserve(&self, end: u64) -> std::io::Result<()> {
        use std::io::Write as _;
        use std::sync::atomic::Ordering;
        let _one = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        if self.end.load(Ordering::Acquire) >= end {
            return Ok(());
        }
        if self.unknown.load(Ordering::Acquire) {
            return Err(std::io::Error::other(
                "the reservation on disk could not be read, and is kept as it is",
            ));
        }
        self.attempts.fetch_add(1, Ordering::Relaxed);
        let beside = self.path.with_extension("new");
        let mut file = std::fs::File::create(&beside)?;
        file.write_all(format!("{end}\n").as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&beside, &self.path)?;
        if let Some(folder) = self.path.parent() {
            std::fs::File::open(folder)?.sync_all()?;
        }
        self.end.store(end, Ordering::Release);
        Ok(())
    }

    pub(super) fn refused(&self, why: &std::io::Error) {
        self.lapsed
            .store(true, std::sync::atomic::Ordering::Release);
        if !self
            .refused
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            eprintln!(
                "clarp-host: the numbers of its events could not be reserved on disk ({why}): a \
                 client that resumes across a crash of this run may be told it missed nothing"
            );
        }
    }

    /// The number `id` is about to be given out: it is covered by what is on disk, and the next
    /// block is on its way once half of this one is used. Lapsed, it touches no disk.
    pub(super) fn cover(self: &Arc<Self>, id: u64) {
        use std::sync::atomic::Ordering;
        let end = self.end.load(Ordering::Acquire);
        if id >= end {
            if self.lapsed.load(Ordering::Acquire) {
                self.retry(id);
                return;
            }
            // Run out before the reservation ahead was on disk: this number waits for it.
            if let Err(why) = self.reserve(id.saturating_add(self.block)) {
                self.refused(&why);
            }
            return;
        }
        if id.saturating_add(self.block / 2) >= end {
            self.ahead(end.saturating_add(self.block));
        }
    }

    /// Lapsed: the reservation is tried again in the background, at most every `RETRY_LAPSED`.
    fn retry(self: &Arc<Self>, id: u64) {
        let mut tried = self.tried.lock().unwrap_or_else(PoisonError::into_inner);
        if tried.is_some_and(|at| at.elapsed() < RETRY_LAPSED) {
            return;
        }
        *tried = Some(std::time::Instant::now());
        drop(tried);
        // The block ahead of the number given out now: numbers given out meanwhile are within it.
        self.ahead(id.saturating_add(self.block));
    }

    /// Writes the reservation up to `end` on a thread of its own, one at a time.
    fn ahead(self: &Arc<Self>, end: u64) {
        use std::sync::atomic::Ordering;
        if self.ahead.swap(true, Ordering::AcqRel) {
            return;
        }
        let reserved = self.clone();
        let spawned = std::thread::Builder::new()
            .name("event-reserve".into())
            .spawn(move || {
                match reserved.reserve(end) {
                    Ok(()) => reserved.lapsed.store(false, Ordering::Release),
                    Err(why) => reserved.refused(&why),
                }
                reserved.ahead.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            self.ahead.store(false, Ordering::Release);
        }
    }
}

