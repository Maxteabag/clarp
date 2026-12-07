//! One owner of the gallery's mutable records and shared files.

use std::collections::{BTreeSet, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use clarp_kernel::gallery::{Image, Index, Refusal};
use clarp_ports::blobs::Blobs;
use clarp_ports::kv::{KeyValue, StoreError, Write};
use tokio::sync::{mpsc, oneshot};

const IMAGES: &str = "media";
const PUBLICATIONS: &str = "media-publication";
const REMOVALS: &str = "remove-media-blob";
const HINTS: &str = "media-hints";
const WAIT: Duration = Duration::from_secs(3);
const QUEUE: usize = 32;

#[derive(Debug)]
pub enum Failure {
    Refused(Refusal),
    Store(String),
    Busy,
    Stopped,
    TimedOut,
    Taken,
}

impl Failure {
    pub fn words(&self) -> &str {
        match self {
            Self::Refused(why) => why.words(),
            Self::Store(why) => why,
            Self::Busy => "the media writer is busy",
            Self::Stopped => "the media writer is unavailable",
            Self::TimedOut => "the media writer did not answer in time",
            Self::Taken => "another file has this id",
        }
    }
}

impl From<Refusal> for Failure {
    fn from(why: Refusal) -> Self {
        Self::Refused(why)
    }
}

impl From<StoreError> for Failure {
    fn from(why: StoreError) -> Self {
        Self::Store(why.to_string())
    }
}

pub(crate) struct Hint {
    pub asset_id: String,
    pub session: String,
    pub agent_id: String,
    pub change: &'static str,
    pub at: i64,
}

impl Hint {
    fn of(row: &Image, change: &'static str, at: i64) -> Self {
        Self {
            asset_id: row.asset.asset_id.clone(),
            session: row.asset.session.clone(),
            agent_id: row.agent_id.clone(),
            change,
            at,
        }
    }
}

fn hint_key(id: &str, change: &str) -> String {
    format!("{change}/{id}")
}

/// Monotonic tombstone tracker shared with concurrent media streamers.
/// Once an asset ID is deleted it is never undeleted; checking `generation`
/// first makes the common case (no deletion since stream start) a single atomic load.
#[derive(Clone, Default)]
pub struct Tombstones {
    generation: Arc<AtomicU64>,
    deleted: Arc<RwLock<HashSet<String>>>,
}

impl Tombstones {
    pub fn mark(&self, id: &str) {
        let mut deleted = self.deleted.write().unwrap_or_else(|p| p.into_inner());
        if deleted.insert(id.to_owned()) {
            self.generation.fetch_add(1, Ordering::Release);
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn is_removed(&self, id: &str, since_generation: u64) -> bool {
        if self.generation.load(Ordering::Acquire) == since_generation {
            return false;
        }
        let deleted = self.deleted.read().unwrap_or_else(|p| p.into_inner());
        deleted.contains(id)
    }
}

/// Everything a media response needs to stream bytes directly from `blobs`
/// without contending on the gallery writer thread per chunk.
pub struct StreamTarget {
    pub image: Image,
    pub total: u64,
    pub blob: String,
    pub blobs: Arc<dyn Blobs>,
    pub tombstones: Tombstones,
    pub generation: u64,
}

const WRITES_PER_MAINTAIN: u32 = 200;
const DELETES_PER_MAINTAIN: u32 = 16;

pub struct Store {
    pub index: Index,
    db: Box<dyn KeyValue>,
    blobs: Arc<dyn Blobs>,
    tombstones: Tombstones,
    pending: BTreeSet<String>,
    due: BTreeSet<String>,
    reclaim: bool,
    writes_since_maintain: u32,
    deletes_since_maintain: u32,
}

impl Store {
    pub fn open(db: Box<dyn KeyValue>, blobs: Arc<dyn Blobs>) -> Result<Self, Failure> {
        let mut index = Index::default();
        let tombstones = Tombstones::default();
        for (_, raw) in db.list(IMAGES)? {
            let image: Image = serde_json::from_slice(&raw)
                .map_err(|why| Failure::Store(format!("bad kept media row: {why}")))?;
            if image.deletion.is_some() {
                tombstones.mark(&image.asset.asset_id);
            }
            index.apply(image);
        }
        let pending = db
            .list(REMOVALS)?
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        Ok(Self {
            index,
            db,
            blobs,
            tombstones,
            pending,
            due: BTreeSet::new(),
            reclaim: false,
            writes_since_maintain: 0,
            deletes_since_maintain: 0,
        })
    }

    fn record(image: &Image) -> Result<Write, Failure> {
        let raw = serde_json::to_vec(image).map_err(|why| Failure::Store(why.to_string()))?;
        Ok((IMAGES.to_owned(), image.asset.asset_id.clone(), Some(raw)))
    }

    /// Fold existing publication history into the index before reclaiming any shared file.
    /// Stored mutations win over older journal rows.
    pub fn import(&mut self, images: Vec<Image>) -> Result<(), Failure> {
        let mut pending = Vec::new();
        let mut seen = BTreeSet::new();
        for image in images {
            if self.index.get(&image.asset.asset_id).is_none()
                && seen.insert(image.asset.asset_id.clone())
            {
                pending.push(image);
            }
        }
        let writes = pending
            .iter()
            .map(Self::record)
            .collect::<Result<Vec<_>, _>>()?;
        if !writes.is_empty() {
            self.db.put_together(&writes)?;
        }
        for image in pending {
            if image.deletion.is_some() {
                self.tombstones.mark(&image.asset.asset_id);
            }
            self.index.apply(image);
        }
        Ok(())
    }

    pub(crate) fn remember_hint(&mut self, id: &str, change: &str) -> Result<(), Failure> {
        self.db.put(HINTS, &hint_key(id, change), b"")?;
        Ok(())
    }

    /// Claim terminal hints on the same writer that publishes and deletes these IDs.
    /// They are advisory: a crash after the durable claim can lose an event but cannot
    /// replay it or undo a publication.
    pub(crate) fn portrait_hints(
        &mut self,
        window: &clarp_kernel::portrait_generation::MediaWindow,
    ) -> Result<Vec<Hint>, Failure> {
        let (kept, discarded) = self.index.published_by(
            &window.session,
            clarp_kernel::portrait_generation::CREATED_BY_PREFIX,
            window.since,
            window.until,
        );
        let candidates = kept
            .into_iter()
            .map(|image| Hint::of(image, "created", image.asset.created_at))
            .chain(discarded.into_iter().filter_map(|image| {
                image
                    .deletion
                    .as_ref()
                    .map(|deleted| Hint::of(image, "deleted", deleted.at))
            }));
        let mut writes = Vec::new();
        let mut hints = Vec::new();
        for hint in candidates {
            let key = hint_key(&hint.asset_id, hint.change);
            if self.db.get(HINTS, &key)?.is_none() {
                writes.push((HINTS.to_owned(), key, Some(Vec::new())));
                hints.push(hint);
            }
        }
        if !writes.is_empty() {
            self.db.put_together(&writes)?;
        }
        hints.sort_unstable_by(|a, b| (a.at, &a.asset_id).cmp(&(b.at, &b.asset_id)));
        Ok(hints)
    }

    /// Takes bytes and records an ID on the same writer that can unlink the bytes.
    /// The journal delivery is owed in the same atomic decision as the gallery row.
    pub fn publish(&mut self, image: Image, bytes: &[u8]) -> Result<(Image, bool), Failure> {
        let (canonical, replace, writes) = self.publication(&image)?;
        self.blobs.put(&canonical.asset.blob(), bytes)?;
        self.db.put_together(&writes)?;
        self.index.apply(canonical.clone());
        Ok((canonical, replace))
    }

    /// A generated pair enters the gallery together. A replay skips an ID that was deleted.
    pub fn publish_pair(&mut self, assets: [(Image, Vec<u8>); 2]) -> Result<(), Failure> {
        let mut accepted = Vec::new();
        let mut writes = Vec::new();
        for (image, bytes) in assets {
            let (canonical, _, planned) = match self.publication(&image) {
                Ok(planned) => planned,
                Err(Failure::Refused(Refusal::Removed(_))) => continue,
                Err(why) => return Err(why),
            };
            self.blobs.put(&canonical.asset.blob(), &bytes)?;
            writes.extend(planned);
            accepted.push(canonical);
        }
        if !writes.is_empty() {
            self.db.put_together(&writes)?;
        }
        for image in accepted {
            self.index.apply(image);
        }
        Ok(())
    }

    fn publication(&self, image: &Image) -> Result<(Image, bool, [Write; 2]), Failure> {
        let id = &image.asset.asset_id;
        let existing = self.index.get(id);
        if let Some(known) = existing {
            if let Some(deletion) = &known.deletion {
                return Err(Refusal::Removed(deletion.at).into());
            }
            if known.asset.blob() != image.asset.blob() {
                return Err(Failure::Taken);
            }
        }
        let replace =
            existing.is_none_or(|known| known.asset.named_only && !image.asset.named_only);
        let mut canonical = if replace {
            image.clone()
        } else {
            existing.cloned().ok_or(Refusal::Unknown)?
        };
        if let Some(known) = existing {
            canonical.favorite_at = known.favorite_at;
        }
        let delivery = serde_json::to_vec(image).map_err(|why| Failure::Store(why.to_string()))?;
        let key = Self::delivery_key(&image.agent_id, id);
        let writes = [
            Self::record(&canonical)?,
            (PUBLICATIONS.to_owned(), key, Some(delivery)),
        ];
        Ok((canonical, replace, writes))
    }

    fn delivery_key(agent_id: &str, asset_id: &str) -> String {
        format!("{agent_id}/{asset_id}")
    }

    pub fn delivered(&mut self, agent_id: &str, asset_id: &str) -> Result<(), Failure> {
        self.db
            .delete(PUBLICATIONS, &Self::delivery_key(agent_id, asset_id))?;
        Ok(())
    }

    pub fn undelivered(&self) -> Result<Vec<Image>, Failure> {
        self.db
            .list(PUBLICATIONS)?
            .into_iter()
            .map(|(_, raw)| {
                serde_json::from_slice(&raw).map_err(|why| Failure::Store(why.to_string()))
            })
            .collect()
    }

    pub fn favorite(
        &mut self,
        id: &str,
        favorite: bool,
        now: i64,
    ) -> Result<(Image, bool), Failure> {
        let current = self.index.get(id).ok_or(Refusal::Unknown)?;
        let Some(updated) = current.favorite(favorite, now)? else {
            return Ok((current.clone(), false));
        };
        self.db.put_together(&[Self::record(&updated)?])?;
        self.index.apply(updated.clone());
        Ok((updated, true))
    }

    pub fn delete(&mut self, id: &str, by: &str, now: i64) -> Result<(Image, bool), Failure> {
        let current = self.index.get(id).ok_or(Refusal::Unknown)?;
        let Some(updated) = current.delete(by, now)? else {
            self.tombstones.mark(id);
            self.due.insert(current.asset.blob());
            return Ok((current.clone(), false));
        };
        let blob = updated.asset.blob();
        self.db.put_together(&[
            Self::record(&updated)?,
            (REMOVALS.to_owned(), blob.clone(), Some(Vec::new())),
        ])?;
        self.tombstones.mark(id);
        self.index.apply(updated.clone());
        self.due.insert(blob.clone());
        self.pending.insert(blob);
        Ok((updated, true))
    }

    /// A concurrent publish is ordered against this check and unlink by the writer. Disk
    /// errors leave the durable work behind, for a later call or a restart to finish.
    pub fn release(&mut self, name: &str) -> Result<(), Failure> {
        if !self.pending.contains(name) {
            return Ok(());
        }
        if !self.index.holds_blob(name) {
            self.blobs.remove(name)?;
        }
        self.db.delete(REMOVALS, name)?;
        self.pending.remove(name);
        Ok(())
    }

    pub fn recover(&mut self, safe: bool) {
        self.reclaim = safe;
        self.due.extend(self.pending.iter().cloned());
    }

    fn release_due(&mut self) {
        let mut released: u32 = 0;
        for name in std::mem::take(&mut self.due) {
            if self.reclaim {
                match self.release(&name) {
                    Ok(()) => released = released.saturating_add(1),
                    Err(why) => {
                        eprintln!(
                            "clarp-host: gallery removal remains pending: {}",
                            why.words()
                        );
                    }
                }
            }
        }
        self.writes_since_maintain = self.writes_since_maintain.saturating_add(1);
        self.deletes_since_maintain = self.deletes_since_maintain.saturating_add(released);
        if self.writes_since_maintain >= WRITES_PER_MAINTAIN
            || self.deletes_since_maintain >= DELETES_PER_MAINTAIN
        {
            self.writes_since_maintain = 0;
            self.deletes_since_maintain = 0;
            let _ = self.db.maintain();
        }
    }

    pub fn content(&self, id: &str) -> Result<(Image, u64), Failure> {
        let image = self.index.get(id).ok_or(Refusal::Unknown)?;
        if let Some(deletion) = &image.deletion {
            return Err(Refusal::Removed(deletion.at).into());
        }
        let total = self
            .blobs
            .len(&image.asset.blob())?
            .ok_or(Refusal::Unknown)?;
        Ok((image.clone(), total))
    }

    /// Verify the asset once on the gallery writer and hand back its immutable blob handle
    /// plus a monotonic tombstone handle for direct concurrent chunk streaming.
    pub fn stream_target(&self, id: &str) -> Result<StreamTarget, Failure> {
        let (image, total) = self.content(id)?;
        let blob = image.asset.blob();
        let generation = self.tombstones.generation();
        Ok(StreamTarget {
            image,
            total,
            blob,
            blobs: self.blobs.clone(),
            tombstones: self.tombstones.clone(),
            generation,
        })
    }

    /// Gate each streamed chunk on the same record as a content request. A tombstone never
    /// sends another chunk even if another image has the same bytes.
    pub fn read(&self, id: &str, offset: u64, most: usize) -> Result<Vec<u8>, Failure> {
        let image = self.index.get(id).ok_or(Refusal::Unknown)?;
        if let Some(deletion) = &image.deletion {
            return Err(Refusal::Removed(deletion.at).into());
        }
        Ok(self.blobs.read(&image.asset.blob(), offset, most)?)
    }
}

type Work = Box<dyn FnOnce(&mut Store) + Send>;

#[derive(Clone)]
pub struct Writer {
    send: mpsc::Sender<Work>,
}

impl Writer {
    pub fn start(mut store: Store) -> Result<Self, std::io::Error> {
        let (send, mut read) = mpsc::channel::<Work>(QUEUE);
        std::thread::Builder::new()
            .name("clarp-gallery".to_owned())
            .spawn(move || {
                // Run initial maintenance off the boot critical path so legacy freelist
                // migration and WAL checkpointing happen cleanly without delaying startup.
                let _ = store.db.maintain();
                while let Some(work) = read.blocking_recv() {
                    work(&mut store);
                    store.release_due();
                }
            })?;
        Ok(Self { send })
    }

    /// The fleet and agent actors never await this writer. A caller waiting for its own
    /// answer has one deadline. A command whose caller timed out before it began is skipped.
    pub async fn ask<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Store) -> Result<T, Failure> + Send + 'static,
    ) -> Result<T, Failure> {
        let (answer, read) = oneshot::channel();
        self.send
            .try_send(Box::new(move |store| {
                if !answer.is_closed() {
                    let _ = answer.send(work(store));
                }
            }))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => Failure::Busy,
                mpsc::error::TrySendError::Closed(_) => Failure::Stopped,
            })?;
        tokio::time::timeout(WAIT, read)
            .await
            .map_err(|_| Failure::TimedOut)?
            .map_err(|_| Failure::Stopped)?
    }

    /// Runs bounded storage maintenance (WAL truncation checkpoint, incremental vacuum,
    /// and `PRAGMA shrink_memory`) on the gallery database through its writer thread.
    pub async fn maintain(&self) -> Result<(), Failure> {
        self.ask(|store| {
            store.writes_since_maintain = 0;
            store.deletes_since_maintain = 0;
            store.db.maintain()?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "gallery_tests.rs"]
mod tests;
