//! Owner speech settings cache, Google credential checks, and Cartesia voice catalogue.

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use clarp_kernel::said::Who;
use clarp_kernel::voice_profile;
use serde_json::Value;
use toml::Table;

use super::profile::{key_of, speaker, speech_view, speech_view_with};
use super::{
    CachedSpeechView, LIST_KEPT, Mouth, env_keys_mask, google_named_in,
};
use crate::fleet::{AgentRecord, Directory};
use crate::owner::{self, OwnerFile};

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
        let has_override = clarp_voice::catalog::SPEECH_SETTING_OVERRIDE_KEYS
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

    pub(super) fn speech_cache_stamp(&self) -> Option<Option<owner::FileStamp>> {
        let Some(path) = self.speech_keys_path.as_deref() else {
            return Some(None);
        };
        owner::FileStamp::snapshot_stamp(Some(path))
    }

    pub(super) fn cached_speech_snapshot(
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
        if entry.view.central_model.is_some()
            && entry
                .view
                .keys
                .iter()
                .any(|key| key == super::central::ENGINE)
                != self.central.available()
        {
            return None;
        }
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

    pub(super) fn store_speech_snapshot(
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
        self.central.apply(speech_view_with(
            owners,
            voices,
            &|provider| self.has_key(provider, owners),
            refusal,
        ))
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
        use super::organization::Route;
        match self.speech_route(Some(record)) {
            Route::LocalOnly | Route::Unavailable => return false,
            Route::Managed(_) => {
                let (_, view) = self.speech_snapshot(&self.fleet.directory()).await;
                return !voice_profile::speech_off(&view, speaker(record));
            }
            Route::Personal => {}
        }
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
            let view = Arc::new(mouth.central.apply(speech_view_with(
                &owners,
                voices,
                &|provider| mouth.has_key(provider, &owners),
                refusal,
            )));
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
        if provider == super::central::ENGINE {
            self.central.available()
        } else if provider == "google" {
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

    pub(super) fn cartesia_list_at(&self) -> String {
        clarp_voice::catalog::cartesia_list_endpoint(
            self.cartesia_at.as_str(),
            clarp_speech::cartesia::VOICES,
        )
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
                let names = clarp_voice::catalog::extract_cartesia_names(&voices);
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
}
