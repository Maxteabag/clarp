use super::*;

impl FleetHandle {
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
        let key = Some(key);
        let found = self.ask(|answer| Ask::Kept { kind, key, answer }).await??;
        Ok(found.into_iter().next().map(|(_, value)| value))
    }

    /// Everything that was left of a kind, ordered by key.
    pub async fn kept_all(&self, kind: &'static str) -> Result<Left, Unavailable> {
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
