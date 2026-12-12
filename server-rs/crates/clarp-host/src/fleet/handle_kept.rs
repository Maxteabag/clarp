use super::*;

/// Read-only WAL handle to `fleet.db` so `Kept`, `Listed`, `Judged`, and `OpeningAudio` reads run
/// beside slow `Keep` / `KeepTogether` commits without blocking on the fleet writer thread
/// (issue 848).
#[derive(Clone)]
pub(crate) struct FleetReader {
    path: std::path::PathBuf,
    alive: std::sync::Weak<()>,
}

impl FleetReader {
    pub(crate) fn new(path: std::path::PathBuf, alive: std::sync::Weak<()>) -> Self {
        Self { path, alive }
    }
}

impl FleetHandle {
    async fn read_committed<T: Send + 'static>(
        &self,
        read: impl FnOnce(
            &dyn clarp_ports::kv::KeyValue,
        ) -> Result<Option<T>, clarp_ports::kv::StoreError>
        + Send
        + 'static,
    ) -> Option<Result<T, Unavailable>> {
        let reader = self.kept_reader.as_ref()?.clone();
        if reader.alive.upgrade().is_none() {
            return Some(Err(Unavailable::new("the fleet is closed".to_string())));
        }
        let outcome = crate::packed::run_heavy(move || {
            clarp_store_sqlite::SqliteKeyValue::read_existing(&reader.path, read)
        })
        .await;
        match outcome {
            Some(Ok(Some(value))) => Some(Ok(value)),
            Some(Ok(None)) | Some(Err(_)) | None => None,
        }
    }

    async fn read_listed_committed(
        &self,
        kind: &'static str,
        as_type: Option<fn(&[u8]) -> bool>,
    ) -> Option<Result<crate::kept::Listed, Unavailable>> {
        let table = shelf(kind);
        let left = self.left_out.clone();
        let log = self.log.clone();
        self.read_committed(move |store| {
            let declared = crate::kept::kind(&table).copied();
            let fits = as_type.unwrap_or_else(|| declared.map_or(crate::kept::any, |k| k.fits));
            let entries = declared.and_then(|k| k.entries);
            let is_register = table == "kept.set-aside";
            let raw = store.list(&table)?;
            let mut listed = crate::kept::Listed {
                read: Vec::with_capacity(raw.len()),
                names: Vec::new(),
            };
            for (key, stored) in raw {
                if !is_register
                    && crate::kept::copy_of(&key).is_some()
                    && left.is_left_out(&table, &key)
                {
                    continue;
                }
                if !fits(&stored) {
                    return Ok(None);
                }
                if let Some(entries) = entries {
                    for at in entries(&stored) {
                        left.left_out(&table, &format!("{key}#{at}"), &log);
                    }
                }
                listed.read.push((key, stored));
            }
            Ok(Some(listed))
        })
        .await
    }
    /// Leaves something small with the Host under a key, in the table of its kind (where a
    /// phone said it is), or takes it away (`None`). It is there after a restart. A kind's
    /// table is its own: nothing the fleet keeps for itself can be written this way.
    pub async fn keep(
        &self,
        kind: &'static str,
        key: String,
        value: Option<Vec<u8>>,
    ) -> Result<(), Unavailable> {
        self.ask(|answer| Ask::Keep {
            kind,
            key,
            value,
            answer,
        })
        .await?
    }

    /// A write nothing waits on failed: said once in the Host's own log, by the kind of
    /// record and the store's words, never by what was to be written.
    pub fn unkept(&self, kind: &str, why: &str) {
        self.log.unkept(kind, why);
    }

    pub fn unread(&self, kind: &str, why: &str) {
        self.log.unread(kind, why);
    }

    /// Keeps as [`Self::keep`] does, for a caller that waits on nothing: a failure is said.
    pub async fn keep_said(&self, kind: &'static str, key: String, value: Option<Vec<u8>>) {
        if let Err(why) = self.keep(kind, key, value).await {
            self.unkept(kind, &why.0);
        }
    }

    pub async fn keep_together(
        &self,
        rows: Vec<(&'static str, String, Vec<u8>)>,
    ) -> Result<(), Unavailable> {
        self.change_together(rows, Vec::new()).await
    }

    pub async fn change_together(
        &self,
        rows: Vec<(&'static str, String, Vec<u8>)>,
        deletes: Vec<(&'static str, String)>,
    ) -> Result<(), Unavailable> {
        if rows.is_empty() && deletes.is_empty() {
            return Ok(());
        }
        let writes = rows
            .into_iter()
            .map(|(kind, key, value)| (shelf(kind), key, Some(value)))
            .chain(
                deletes
                    .into_iter()
                    .map(|(kind, key)| (shelf(kind), key, None)),
            )
            .collect();
        self.ask(|answer| Ask::KeepTogether { writes, answer })
            .await?
    }

    pub async fn opening_audio(
        &self,
        agent: &str,
        turn: u64,
    ) -> Result<Option<Vec<u8>>, Unavailable> {
        let Some(key) = clarp_kernel::rings::binding::key(agent, turn) else {
            return Ok(None);
        };
        if let Some(read) = self
            .read_committed(move |store| store.get(&shelf("opening_by_turn"), &key).map(Some))
            .await
        {
            return read;
        }
        self.ask(|answer| Ask::OpeningAudio {
            agent: agent.to_owned(),
            turn,
            answer,
        })
        .await?
    }

    /// What was left of a kind under a key.
    pub async fn kept(
        &self,
        kind: &'static str,
        key: String,
    ) -> Result<Option<Vec<u8>>, Unavailable> {
        let table = shelf(kind);
        let lookup = key.clone();
        let left = self.left_out.clone();
        if let Some(read) = self
            .read_committed(move |store| {
                let found = store.get(&table, &lookup)?;
                Ok(Some(found.filter(|_| !left.is_left_out(&table, &lookup))))
            })
            .await
        {
            return read;
        }
        let key = Some(key);
        let found = self.ask(|answer| Ask::Kept { kind, key, answer }).await??;
        Ok(found.into_iter().next().map(|(_, value)| value))
    }

    /// Everything that was left of a kind, ordered by key.
    pub async fn kept_all(&self, kind: &'static str) -> Result<Left, Unavailable> {
        let table = shelf(kind);
        let left = self.left_out.clone();
        if let Some(read) = self
            .read_committed(move |store| {
                let found = store.list(&table)?;
                Ok(Some(
                    found
                        .into_iter()
                        .filter(|(key, _)| !left.is_left_out(&table, key))
                        .collect(),
                ))
            })
            .await
        {
            return read;
        }
        let kept: Left = self
            .ask(|answer| Ask::Kept {
                kind,
                key: None,
                answer,
            })
            .await??;
        // A copy set aside and a row left out are no desk's: the fleet's own read hides them
        // (`Fleet::kept`).
        Ok(kept)
    }

    /// Every record of a kind of rows, judged as its desk's type as it is read (`kept.rs`): those
    /// that can be read, and one that cannot left out, counted and said.
    pub async fn kept_rows<T: serde::de::DeserializeOwned>(
        &self,
        kind: &'static str,
    ) -> Result<crate::kept::Rows<T>, Unavailable> {
        let as_type = Some(crate::kept::fits::<T> as fn(&[u8]) -> bool);
        if let Some(read) = self.read_listed_committed(kind, as_type).await {
            return read.map(crate::kept::typed);
        }
        let listed = self
            .ask(|answer| Ask::Listed {
                kind,
                as_type,
                answer,
            })
            .await??;
        Ok(crate::kept::typed(listed))
    }

    /// Every record of a kind judged when read, each judged as it is read by the one judge
    /// (`kept.rs`): those that are its desk's, ordered by key. The only way such a kind is
    /// read whole.
    pub async fn kept_listed(&self, kind: &'static str) -> Result<Left, Unavailable> {
        if let Some(read) = self.read_listed_committed(kind, None).await {
            return read.map(|listed| listed.read);
        }
        let listed = self
            .ask(|answer| Ask::Listed {
                kind,
                as_type: None,
                answer,
            })
            .await??;
        Ok(listed.read)
    }

    /// One record of a kind, read when its desk asks for it (`kept.rs`): one that is not its
    /// desk's is judged (a book's set aside under `<key>.unreadable` first, a write the store
    /// refuses being the answer), counted and said, and the desk is answered nothing.
    pub async fn kept_book(
        &self,
        kind: &'static str,
        key: String,
    ) -> Result<Option<Vec<u8>>, Unavailable> {
        Ok(self.judged(kind, key).await?.read())
    }

    /// What `kept_book` reads, with whether a record was there and did not fit, for a desk that
    /// would otherwise write over what it could not see.
    pub async fn judged(
        &self,
        kind: &'static str,
        key: String,
    ) -> Result<crate::kept::Found, Unavailable> {
        let table = shelf(kind);
        let lookup = key.clone();
        let left = self.left_out.clone();
        let log = self.log.clone();
        if let Some(read) = self
            .read_committed(move |store| {
                let Some(stored) = store.get(&table, &lookup)? else {
                    if left.is_left_out(&table, &crate::kept::copy_name(&lookup, 1)) {
                        return Ok(Some(crate::kept::Found::Unfit));
                    }
                    return Ok(Some(crate::kept::Found::Absent));
                };
                let Some(declared) = crate::kept::kind(&table) else {
                    return Ok(Some(crate::kept::Found::Read(stored)));
                };
                if !(declared.fits)(&stored) {
                    return Ok(None);
                }
                if let Some(entries) = declared.entries {
                    for at in entries(&stored) {
                        left.left_out(&table, &format!("{lookup}#{at}"), &log);
                    }
                }
                Ok(Some(crate::kept::Found::Read(stored)))
            })
            .await
        {
            return read;
        }
        self.ask(|answer| Ask::Judged { kind, key, answer }).await?
    }

    /// A book's document, read entry by entry through the loader: a document that is not its
    /// desk's is set aside (`kept_book`); an entry that is not is carried out of it, counted and
    /// said, to be put back with every save (`kept::saved`).
    pub async fn read_book<B, I>(
        &self,
        kind: &'static str,
        key: &str,
        fields: &[&str],
    ) -> Result<(B, crate::kept::Carried), Unavailable>
    where
        B: serde::de::DeserializeOwned + Default,
        I: serde::de::DeserializeOwned,
    {
        let kept = self.kept_book(kind, key.to_string()).await?;
        let Some(mut document) =
            kept.and_then(|kept| serde_json::from_slice::<serde_json::Value>(&kept).ok())
        else {
            return Ok((B::default(), crate::kept::Carried::default()));
        };
        let carried = crate::kept::carry::<B, I>(&mut document, fields);
        for at in carried.labels() {
            self.leave_out(kind, &format!("{key}#{at}"));
        }
        let book = serde_json::from_value(document).unwrap_or_default();
        Ok((book, carried))
    }

    /// After a book's save: an entry carried out of it whose key the desk wrote since is repaired
    /// by that write (`Carried::written_over`): said as written anew, counted and carried no more.
    pub fn written_over(
        &self,
        kind: &str,
        key: &str,
        carried: &std::sync::Mutex<crate::kept::Carried>,
        saved: &impl serde::Serialize,
    ) {
        let Ok(document) = serde_json::to_value(saved) else {
            return;
        };
        let Ok(mut carried) = carried.lock() else {
            return;
        };
        for (field, entry) in carried.written_over(&document) {
            carried.forget(&field, &entry);
            let at = format!("{key}#{field}.{entry}");
            self.left_out.written(&shelf(kind), &at, &self.log);
        }
    }

    /// A record of a kind left out by a desk that could not use it: counted and said by its
    /// kind and key, as the loader leaves one out.
    pub fn leave_out(&self, kind: &str, key: &str) {
        self.left_out.left_out(&shelf(kind), key, &self.log);
    }

    /// A record left out by a desk is now used after all: no longer counted, and said.
    pub fn recovered(&self, kind: &str, key: &str) {
        self.left_out.recovered(&shelf(kind), key, &self.log);
    }

    /// Says what became of a push to a token. Does not wait.
    pub fn pushed(&self, token: String, outcome: Pushed) {
        let _ = self.tx.send(Ask::Pushed { token, outcome });
    }

    pub(crate) async fn active_computer_jobs(&self) -> Result<usize, Unavailable> {
        self.ask(|answer| Ask::ActiveComputerJobs { answer }).await
    }

    pub async fn computer_jobs(&self) -> Result<Vec<Job>, Unavailable> {
        self.ask(|answer| Ask::ComputerJobs { answer }).await
    }
    pub async fn computer_job(&self, id: String) -> Result<Option<ComputerJob>, Unavailable> {
        self.ask(|answer| Ask::ComputerJob { id, answer }).await
    }
    /// Completes once this generation is no longer active. An absent, terminal or
    /// superseded run returns immediately. A closed fleet reports an error.
    pub async fn wait_computer_job_end(
        &self,
        id: String,
        generation: u64,
    ) -> Result<(), Unavailable> {
        if let Some(mut signal) = self
            .ask(|answer| Ask::WatchComputerJob {
                id,
                generation,
                answer,
            })
            .await?
        {
            signal
                .wait_for(|ended| *ended)
                .await
                .map_err(|_| Unavailable::new("the fleet is closed".into()))?;
        }
        Ok(())
    }

    /// An internal caller registers its kind, then uses the same generation-fenced
    /// commands as an agent worker. There is no public route to manufacture jobs.
    pub async fn change_computer_job(
        &self,
        command: JobCommand,
    ) -> Result<Result<JobChange, ComputerJobRefusal>, Unavailable> {
        self.ask(|answer| Ask::ChangeComputerJob {
            command,
            writes: Vec::new(),
            answer,
        })
        .await
    }

    /// Commit a successful generation together with its results. A cancelled, ended or
    /// superseded generation cannot publish any of these records.
    pub(crate) async fn finish_computer_job_with(
        &self,
        id: String,
        generation: u64,
        rows: Vec<(&'static str, String, Option<Vec<u8>>)>,
    ) -> Result<Result<JobChange, ComputerJobRefusal>, Unavailable> {
        let command = JobCommand::Finish {
            id,
            generation,
            worker: clarp_kernel::jobs::Worker::none(),
            failed: None,
        };
        let writes = rows
            .into_iter()
            .map(|(kind, key, value)| (shelf(kind), key, value))
            .collect();
        self.ask(|answer| Ask::ChangeComputerJob {
            command,
            writes,
            answer,
        })
        .await
    }

    /// Gives a background job's id to an agent. A job's id is one name on the whole Host:
    /// the inner error identifies its existing owner.
    pub async fn claim_job(
        &self,
        job_id: String,
        agent_id: String,
    ) -> Result<Result<(), JobOwner>, Unavailable> {
        self.ask(|answer| Ask::ClaimJob {
            job_id,
            agent_id,
            answer,
        })
        .await
    }

    /// The agent a background job's id belongs to.
    pub async fn job_owner(&self, job_id: String) -> Result<Option<String>, Unavailable> {
        self.ask(|answer| Ask::JobOwner { job_id, answer }).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod wal_reads_tests {
    use super::*;
    use clarp_ports::blobs::BlobEngine;
    use clarp_ports::clock::SystemClock;
    use clarp_ports::kv::{KeyValue, KeyValueEngine, StoreError, Write};
    use clarp_store_mem::{MemBlobs, MemEngine};
    use clarp_store_sqlite::SqliteKeyValue;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    struct DelayPut {
        inner: Box<dyn KeyValue>,
        delay_ms: Arc<AtomicU64>,
    }

    impl KeyValue for DelayPut {
        fn get(&self, table: &str, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
            self.inner.get(table, key)
        }
        fn put(&mut self, table: &str, key: &str, value: &[u8]) -> Result<(), StoreError> {
            let ms = self.delay_ms.load(Ordering::Acquire);
            if ms > 0 && table.starts_with("kept.") {
                std::thread::sleep(Duration::from_millis(ms));
            }
            self.inner.put(table, key, value)
        }
        fn put_together(&mut self, writes: &[Write]) -> Result<(), StoreError> {
            self.inner.put_together(writes)
        }
        fn delete(&mut self, table: &str, key: &str) -> Result<bool, StoreError> {
            self.inner.delete(table, key)
        }
        fn list(&self, table: &str) -> Result<Vec<(String, Vec<u8>)>, StoreError> {
            self.inner.list(table)
        }
    }

    #[tokio::test]
    async fn kept_and_listed_reads_do_not_block_behind_slow_keep_commit() {
        let dir = std::env::temp_dir().join(format!("clarp-848-fleet-{}", crate::ids::hex(8)));
        std::fs::create_dir_all(&dir).unwrap();
        let delay_ms = Arc::new(AtomicU64::new(0));
        let sqlite = SqliteKeyValue::new()
            .open(&dir.join("fleet.db"))
            .unwrap();
        let store: Box<dyn KeyValue> = Box::new(DelayPut {
            inner: sqlite,
            delay_ms: delay_ms.clone(),
        });
        let path = dir.to_str().unwrap();
        let config = crate::config::Config::from_args(
            ["--data", path, "--run", path, "--cwd", path]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        let works = crate::fleet::Works {
            teams: None,
            runtime: tokio::runtime::Handle::current(),
            opening_gate: crate::calls::opening_launch::channel().0,
            config: Arc::new(config),
            engine: Arc::new(MemEngine::new()),
            codecs: clarp_codec::standard_set("none").unwrap(),
            launcher: Arc::new(
                crate::launcher::Launcher::by_name("direct", dir.join("no-shim")).unwrap(),
            ),
            clock: Arc::new(SystemClock),
            hub: Arc::new(crate::hub::Hub::new(0)),
            revisions: Arc::default(),
            tool_env: vec![],
            pusher: crate::pusher::pusher().0,
            blobs: MemBlobs::new().open(&dir).unwrap(),
            portrait_hints: None,
            speaks: crate::voice::mouth().0,
            telling: crate::telling::Telling::new(crate::owner::OwnerFile::new(Some(
                dir.join("absent"),
            ))),
            tally: crate::usage::tally().0,
            turns: Arc::default(),
            pools: vec![],
            log: crate::unkept::Log::stderr(Arc::new(SystemClock)),
            left_out: Arc::default(),
            org: crate::org::OrgState::new(),
        };
        let fleet = crate::fleet::start(works, store).unwrap();

        fleet
            .keep("opening_by_turn", "k1".into(), Some(br#"{"v":1}"#.to_vec()))
            .await
            .unwrap();

        // Slow down subsequent `kept.*` commits to 1,500 ms.
        delay_ms.store(1_500, Ordering::Release);
        let writer = fleet.clone();
        let write_started = Instant::now();
        let write_task = tokio::spawn(async move {
            writer
                .keep("opening_by_turn", "k2".into(), Some(br#"{"v":2}"#.to_vec()))
                .await
                .unwrap();
            write_started.elapsed()
        });
        tokio::time::sleep(Duration::from_millis(150)).await;

        let t0 = Instant::now();
        let got_one = fleet.kept("opening_by_turn", "k1".into()).await.unwrap();
        let got_all = fleet.kept_all("opening_by_turn").await.unwrap();
        let got_listed = fleet.kept_listed("opening_by_turn").await.unwrap();
        let got_rows: crate::kept::Rows<serde_json::Value> =
            fleet.kept_rows("opening_by_turn").await.unwrap();
        let got_book = fleet
            .kept_book("opening_by_turn", "k1".into())
            .await
            .unwrap();
        let read_elapsed = t0.elapsed();

        assert!(
            read_elapsed < Duration::from_millis(300),
            "fleet WAL reads blocked behind slow Keep commit: {} ms",
            read_elapsed.as_millis()
        );
        assert_eq!(got_one, Some(br#"{"v":1}"#.to_vec()));
        assert_eq!(got_all, vec![("k1".into(), br#"{"v":1}"#.to_vec())]);
        assert_eq!(got_listed, vec![("k1".into(), br#"{"v":1}"#.to_vec())]);
        assert_eq!(got_rows.read.len(), 1);
        assert_eq!(got_book, Some(br#"{"v":1}"#.to_vec()));

        let write_elapsed = write_task.await.unwrap();
        assert!(
            write_elapsed >= Duration::from_millis(1_200),
            "expected slow Keep >= 1200 ms, got {} ms",
            write_elapsed.as_millis()
        );

        let after_commit = fleet.kept_listed("opening_by_turn").await.unwrap();
        assert_eq!(after_commit.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
