//! Fleet persistence, owner settings, push token registration, and device pairing.

use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use clarp_kernel::devices::{self, PushRow};

use crate::agent::Unavailable;
use crate::pairing::{self, Issued, Paired, PendingCode, Scope};

use super::computer_jobs::JobOwner;
use super::directory::{apart, can_receive};
use super::{
    CODES, DEVICES, Directory, Fleet, JOBS, Left, PUSH, PushRegistration, Pushed, SETTINGS, shelf,
};

impl Fleet {
    pub(super) fn keep(&mut self, kind: &str, key: &str, value: Option<Vec<u8>>) -> Result<(), Unavailable> {
        let table = shelf(kind);
        let done = match value {
            Some(value) => self.store.put(&table, key, &value),
            None => self.store.delete(&table, key).map(|_| ()),
        };
        done.map(|()| {
            self.epochs.kept.fetch_add(1, Ordering::Release);
            if kind == "janitors" {
                self.epochs.janitors_kept.fetch_add(1, Ordering::Release);
            }
        })
        .map_err(|error| Unavailable::new(error.to_string()))
    }

    pub(super) fn kept(&self, kind: &str, key: Option<&str>) -> Result<Left, Unavailable> {
        let table = shelf(kind);
        let found = match key {
            Some(key) => self.store.get(&table, key).map(|value| {
                let value = value.map(|value| (key.to_string(), value));
                value.into_iter().collect::<Left>()
            }),
            None => self.store.list(&table),
        };
        let found = found.map_err(|error| Unavailable::new(error.to_string()))?;
        // What the judge holds is no desk's (`kept.rs`): a row left out, until the owner repairs
        // or deletes it, and a copy set aside, known by the count and not by its name.
        let left = &self.works.left_out;
        Ok(found
            .into_iter()
            .filter(|(key, _)| !left.is_left_out(&table, key))
            .collect())
    }

    pub(super) fn claim_job(
        &mut self,
        job_id: String,
        agent_id: String,
    ) -> Result<Result<(), JobOwner>, Unavailable> {
        if self.computer_jobs.contains(&job_id) {
            return Ok(Err(JobOwner::Computer));
        }
        match self.jobs.get(&job_id) {
            Some(owner) if *owner != agent_id => Ok(Err(JobOwner::Agent(owner.clone()))),
            Some(_) => Ok(Ok(())),
            None => {
                self.store
                    .put(JOBS, &job_id, agent_id.as_bytes())
                    .map_err(|error| Unavailable::new(error.to_string()))?;
                self.jobs.insert(job_id, agent_id);
                Ok(Ok(()))
            }
        }
    }

    pub(super) fn append_voice(&mut self, rows: Vec<serde_json::Value>) -> Result<usize, Unavailable> {
        if rows.is_empty() {
            return Ok(0);
        }
        // The high-water mark is committed with the batch. A failed write consumes no IDs,
        // and a restart never reads the owner's transcripts just to discover the next one.
        let cursor = shelf("voice-event-sequence");
        let table = shelf("voice-events");
        // Judged as it is read (`kept.rs`): one that is not eight bytes is moved aside, and the
        // sequence is not begun anew over the events it numbered.
        let (left, log) = (&self.works.left_out, &self.works.log);
        let found = crate::kept::judged(self.store.as_mut(), &cursor, "last", left, log)
            .map_err(|e| Unavailable::new(e.to_string()))?;
        let mut last = match found {
            crate::kept::Found::Absent => 0,
            crate::kept::Found::Read(bytes) => u64::from_be_bytes(
                bytes
                    .try_into()
                    .map_err(|_| Unavailable::new("invalid voice event sequence".into()))?,
            ),
            crate::kept::Found::Unfit => {
                return Err(Unavailable::new("invalid voice event sequence".into()));
            }
        };
        let count = rows.len();
        let mut writes = Vec::with_capacity(count + 1);
        for mut row in rows {
            last = last
                .checked_add(1)
                .ok_or_else(|| Unavailable::new("voice event sequence exhausted".into()))?;
            row["event_id"] = serde_json::json!(last);
            let bytes = serde_json::to_vec(&row)
                .map_err(|_| Unavailable::new("cannot encode voice event".into()))?;
            writes.push((table.clone(), format!("{last:020}"), Some(bytes)));
        }
        writes.push((cursor, "last".into(), Some(last.to_be_bytes().to_vec())));
        self.store
            .put_together(&writes)
            .map_err(|e| Unavailable::new(e.to_string()))?;
        Ok(count)
    }

    pub(super) fn now_ms(&self) -> i64 {
        self.works.clock.now_ms()
    }

    pub(super) fn publish(&self) {
        let settings = Arc::new(self.settings.clone());
        // The one that works out what agents' tools are told reads the same settings.
        self.works.telling.settings_are(settings.clone());
        let (roster, janitors, oracle_internal) = apart(&self.members);
        self.directory.send_replace(Arc::new(Directory {
            launch_usage: self.launch_usage.clone(),
            cwd_owners: self.cwd_owners.clone(),
            members: roster,
            janitors,
            oracle_internal,
            focus: self.focus.clone(),
            devices: self.devices.clone(),
            push: Arc::new(self.push.clone()),
            legacy_peers: self.legacy_peers.clone(),
            settings,
            coordination: crate::hidden_coordination::Roster::of(
                &self.settings,
                self.members.iter().map(|member| &member.record),
            ),
            personas: self.book.clone(),
            gone: Arc::new(self.gone.clone()),
            index: OnceLock::new(),
        }));
        self.epochs.directory.fetch_add(1, Ordering::Release);
    }

    /// Writes settings and publishes them. Only what has a dot in its key is a setting.
    pub(super) fn set(&mut self, settings: Vec<(String, String)>) -> Result<(), Unavailable> {
        let mut writes = Vec::with_capacity(settings.len());
        for (key, text) in &settings {
            if !key.contains('.') {
                return Err(Unavailable::new(format!("`{key}` is no setting")));
            }
            writes.push((
                SETTINGS.to_string(),
                key.clone(),
                Some(text.as_bytes().to_vec()),
            ));
        }
        self.store
            .put_together(&writes)
            .map_err(|error| Unavailable::new(error.to_string()))?;
        use clarp_kernel::while_busy::{KEY, WhileBusy};
        let before = WhileBusy::stored(self.settings.get(KEY).map(String::as_str));
        self.settings.extend(settings);
        let after = WhileBusy::stored(self.settings.get(KEY).map(String::as_str));
        self.publish();
        if after != before {
            self.works.hub.publish(
                serde_json::json!({"type": crate::send_settings::CHANGED, "while_busy": after.name()}),
                self.now_ms(),
            );
            // Whether the owner's Send waits for a running turn follows the setting: every
            // agent's availability is looked at again (`availability::OwnerWaits::under`).
            for member in &self.members {
                self.works.hub.availability_moved(&member.record.agent_id);
            }
        }
        Ok(())
    }

    pub(super) fn set_coordination(
        &mut self,
        chat: Option<(String, String)>,
        choice: Option<clarp_kernel::hidden_coordination::Visibility>,
    ) -> Result<clarp_kernel::hidden_coordination::Visibility, Unavailable> {
        use clarp_kernel::hidden_coordination::{self as rules, Visibility};
        let (key, at) = if let Some((id, _)) = &chat {
            let Some(at) = self.place_of(id) else {
                return Err(Unavailable::new("no such agent".to_owned()));
            };
            (rules::chat_key(id), Some(at))
        } else {
            (rules::GLOBAL_KEY.to_owned(), None)
        };
        self.set(vec![(key, choice.map_or("", Visibility::word).to_owned())])?;
        for member in &self.members {
            if chat
                .as_ref()
                .is_none_or(|(id, _)| *id == member.record.agent_id)
            {
                member.agent.refresh_telling();
            }
        }
        // What the chat shows now: the choice made, or what holds for it without one.
        let effective = choice.unwrap_or_else(|| match at {
            Some(at) => {
                crate::hidden_coordination::chat_choices(&self.settings, &self.members[at].record).0
            }
            None => self
                .settings
                .get(rules::GLOBAL_KEY)
                .and_then(|value| Visibility::read(value))
                .unwrap_or_default(),
        });
        let told = |session: Option<&str>, visibility: Visibility| {
            let mut event = serde_json::json!({"type": "agent-roster", "kind": rules::ROSTER_KIND,
                                   "coordination_visibility": visibility});
            if let Some(session) = session {
                event["session"] = serde_json::json!(session);
            }
            event
        };
        let now = self.now_ms();
        let session = chat.as_ref().map(|(_, session)| session.as_str());
        self.works.hub.publish(told(session, effective), now);
        // An app sets every chat without a choice of its own to the Host's new value. A chat
        // that does not follow it (a helper's own) is told its value right after, so no app
        // shows it under the Host's.
        if chat.is_none() {
            for member in &self.members {
                let (default, own) =
                    crate::hidden_coordination::chat_choices(&self.settings, &member.record);
                if own.is_none() && default != effective {
                    let event = told(Some(&member.record.session), default);
                    self.works.hub.publish(event, now);
                }
            }
        }
        Ok(effective)
    }

    pub(super) fn set_chat_view(
        &mut self,
        agent: &str,
        session: &str,
        view: clarp_kernel::chat_view::View,
    ) -> Result<bool, Unavailable> {
        if self.place_of_any(agent).is_none() {
            return Ok(false);
        }
        self.set(vec![(
            clarp_kernel::chat_view::setting_key(agent),
            view.word().to_owned(),
        )])?;
        self.works.hub.publish(
            serde_json::json!({
                "type": "agent-roster", "kind": "chat_view", "session": session, "chat_view": view
            }),
            self.now_ms(),
        );
        Ok(true)
    }

    /// Keeps rows of the push register as a change left them, and publishes the register.
    pub(super) fn keep_push(&mut self, changed: &[PushRow]) -> Result<(), Unavailable> {
        if !changed.is_empty() {
            let writes = changed
                .iter()
                .map(|row| {
                    let stored = serde_json::to_vec(row)
                        .map_err(|error| Unavailable::new(error.to_string()))?;
                    Ok((PUSH.to_owned(), row.token.clone(), Some(stored)))
                })
                .collect::<Result<Vec<_>, Unavailable>>()?;
            self.store
                .put_together(&writes)
                .map_err(|error| Unavailable::new(error.to_string()))?;
            self.push.apply(changed);
            self.publish();
        }
        Ok(())
    }

    pub(super) fn push_register(
        &mut self,
        asked: &PushRegistration,
    ) -> Result<Result<(), devices::Refused>, Unavailable> {
        // A phone already registered under this pairing can retry without rewriting
        // its row. A new pairing must still pass through the ownership transfer.
        if !asked.owner.is_empty()
            && asked.platform.trim() == "ios"
            && devices::provider_for("ios", &asked.provider) == "apns"
        {
            let token = devices::canonical_token(&asked.token);
            if self.push.row(&token).is_some_and(|row| {
                row.principal == asked.owner
                    && row.disabled_at.is_none()
                    && row.platform == "ios"
                    && (row.provider == "apns" || row.provider.is_empty())
            }) {
                return Ok(Ok(()));
            }
        }
        let registered = self.push.register(
            &devices::Registration {
                token: &asked.token,
                session: &asked.session,
                environment: &asked.environment,
                platform: &asked.platform,
                base_url: &asked.base_url,
                push_grant: &asked.push_grant,
                owner: &asked.owner,
                provider: &asked.provider,
                modes: &asked.modes,
            },
            self.works.clock.now_ms(),
        );
        match registered {
            Ok(changed) => {
                let previous: BTreeSet<_> = changed
                    .iter()
                    .filter_map(|row| {
                        let old = self.push.row(&row.token)?;
                        (!old.principal.is_empty() && old.principal != row.principal)
                            .then(|| old.principal.clone())
                    })
                    .collect();
                self.keep_push(&changed)?;
                for old in previous {
                    let valid = can_receive(&self.devices, &old);
                    eprintln!(
                        "clarp-host: deviceTokenOwnerTransferred from={old} to={} previous_valid={valid}",
                        asked.owner
                    );
                }
                Ok(Ok(()))
            }
            Err(why) => Ok(Err(why)),
        }
    }

    pub(super) fn push_disable(
        &mut self,
        token: &str,
        owner: &str,
        only_owner: Option<&str>,
    ) -> Result<Result<usize, devices::Refused>, Unavailable> {
        match self.push.disable(token, owner, only_owner, self.now_ms()) {
            Ok(changed) => self.keep_push(&changed).map(|()| Ok(changed.len())),
            Err(why) => Ok(Err(why)),
        }
    }

    pub(super) fn pushed(&mut self, token: &str, outcome: Pushed) {
        let now = self.now_ms();
        let changed = match outcome {
            Pushed::Sent => self.push.pushed(token, now),
            Pushed::Dead => self.push.dead(token, now),
            Pushed::GrantRevoked => self.push.grant_revoked(token),
        };
        if let Some(row) = changed
            && let Err(why) = self.keep_push(&[row])
        {
            eprintln!(
                "clarp-host: what became of a push could not be kept: {}",
                why.0
            );
        }
    }

    pub(super) fn issue(
        &mut self,
        device_name: &str,
        scope: Scope,
        ttl_seconds: i64,
        agent_issued: bool,
    ) -> Result<Issued, String> {
        let now = self.now_ms();
        let (issued, mut pending) = pairing::issue(device_name, scope, ttl_seconds, now)?;
        pending.agent_issued = agent_issued;
        // Codes that ran out are swept when the next one is made.
        for (digest, stored) in self.store.list(CODES).map_err(|error| error.to_string())? {
            let expired = serde_json::from_slice::<PendingCode>(&stored)
                .map_or(true, |code| code.expires_at < now);
            if expired {
                // One that stays is swept again when the next code is made.
                if let Err(why) = self.store.delete(CODES, &digest) {
                    self.works.log.unkept("pairing code", &why.to_string());
                }
            }
        }
        let stored = serde_json::to_vec(&pending).map_err(|error| error.to_string())?;
        self.store
            .put(CODES, &pairing::digest(&issued.code), &stored)
            .map_err(|error| error.to_string())?;
        Ok(issued)
    }

    pub(super) fn exchange(&mut self, code: &str, device_name: &str) -> Result<Paired, String> {
        let code = code.trim();
        if !pairing::looks_like_a_code(code) {
            return Err("invalid pairing code".to_string());
        }
        let digest = pairing::digest(code);
        let pending = self
            .store
            .get(CODES, &digest)
            .map_err(|error| error.to_string())?
            .and_then(|stored| serde_json::from_slice::<PendingCode>(&stored).ok())
            .ok_or("pairing code is invalid or already used")?;
        let (paired, device) = pairing::redeem(&pending, device_name, self.now_ms())?;
        let stored = serde_json::to_vec(&device).map_err(|error| error.to_string())?;
        // The device first, then the code is gone: a crash between the two leaves a device
        // nobody has the token of, never a code that works twice.
        self.store
            .put(DEVICES, &device.device_id, &stored)
            .map_err(|error| error.to_string())?;
        self.store
            .delete(CODES, &digest)
            .map_err(|error| error.to_string())?;
        self.devices
            .insert(device.token_hash.clone(), Arc::new(device));
        self.publish();
        Ok(paired)
    }

    pub(super) fn revoke(&mut self, device_id: &str) -> Result<bool, Unavailable> {
        let Some(device) = self
            .devices
            .values()
            .find(|device| device.device_id == device_id)
            .cloned()
        else {
            return Ok(false);
        };
        let mut revoked = (*device).clone();
        revoked.revoked_at = Some(self.now_ms());
        let stored =
            serde_json::to_vec(&revoked).map_err(|error| Unavailable::new(error.to_string()))?;
        self.store
            .put(DEVICES, device_id, &stored)
            .map_err(|error| Unavailable::new(error.to_string()))?;
        self.devices.remove(&device.token_hash);
        self.publish();
        // Its push tokens stop at once: a revoked phone is not shown what agents say. The rows
        // keep their owner, and come back only when a paired device registers the token again.
        if let Ok(stopped) = self.push.disable("", device_id, None, self.now_ms()) {
            self.keep_push(&stopped)?;
        }
        Ok(true)
    }
}
