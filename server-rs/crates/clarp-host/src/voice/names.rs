//! Voice labels are fetched and persisted off the profile and catalogue read paths.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use clarp_kernel::said::{self, CARTESIA, ELEVENLABS};
use clarp_kernel::voice_names::{self, CatalogueVoice, Refusal, Snapshot};
use clarp_speech::LookupError;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::Mouth;
use crate::ids;

type ProviderNames = BTreeMap<String, String>;
type Used = BTreeMap<String, BTreeMap<String, BTreeSet<String>>>;

fn record(used: &mut Used, provider: &str, id: String, holder: &str) {
    if id.is_empty() {
        return;
    }
    let holders = used
        .entry(provider.into())
        .or_default()
        .entry(id)
        .or_default();
    if !holder.is_empty() {
        holders.insert(holder.into());
    }
}

#[derive(Default)]
struct Stored {
    stamp: Option<(SystemTime, u64)>,
    snapshot: Snapshot,
    hash: Option<String>,
}

pub(super) struct Desk {
    path: PathBuf,
    current: Mutex<Stored>,
    refreshing: Mutex<()>,
}

struct Provider {
    key: String,
    endpoint: String,
}

#[derive(Default)]
struct Sources {
    cartesia: Option<Provider>,
    elevenlabs: Option<Provider>,
}

impl Desk {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            current: Mutex::default(),
            refreshing: Mutex::default(),
        }
    }

    pub(super) fn snapshot(&self) -> (Snapshot, Option<String>) {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        (current.snapshot.clone(), current.hash.clone())
    }

    pub(super) fn hash(&self) -> Option<String> {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .hash
            .clone()
    }

    fn publish(&self, stored: Stored) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = stored;
    }

    fn read(&self) -> io::Result<()> {
        let meta = match fs::metadata(&self.path) {
            Ok(meta) => meta,
            Err(why) if why.kind() == io::ErrorKind::NotFound => {
                self.publish(Stored::default());
                return Ok(());
            }
            Err(why) => return Err(why),
        };
        let stamp = Some((meta.modified()?, meta.len()));
        if self
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stamp
            == stamp
        {
            return Ok(());
        }
        let raw = fs::read(&self.path)?;
        let hash = Some(digest(&raw));
        let snapshot = match serde_json::from_slice::<Value>(&raw) {
            Ok(value) => Snapshot::from_file(&value),
            Err(why) => {
                eprintln!("voiceNamesReadFail {why}");
                Snapshot::from_file(&Value::Null)
            }
        };
        self.publish(Stored {
            stamp,
            snapshot,
            hash,
        });
        Ok(())
    }

    fn start_due(&self, sources: &Sources) -> bool {
        let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let age = current
            .stamp
            .map(|(modified, _)| modified.elapsed().unwrap_or_default());
        voice_names::start_due(age, current.snapshot.format)
            || sources.key_changed(&current.snapshot)
    }

    /// Return whether the catalogue needs a retry.
    fn refresh(&self, sources: &Sources, used: &Used, retry: bool) -> io::Result<bool> {
        let Ok(_refresh) = self.refreshing.try_lock() else {
            return Ok(false);
        };
        self.read()?;
        let (before, old_hash, modified) = {
            let current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
            (
                current.snapshot.clone(),
                current.hash.clone(),
                current.stamp.map(|(time, _)| time),
            )
        };
        let (fetched, failed) = sources.fetch(&before, used, retry);
        let mut snapshot = before.clone();
        let Some(newly_gone) = snapshot.refresh(fetched, sources.has_key(), failed) else {
            return Ok(failed);
        };
        let hash = if old_hash.is_some() && snapshot == before {
            if failed {
                return Ok(failed);
            }
            File::open(&self.path)?.set_modified(SystemTime::now())?;
            old_hash
        } else {
            let raw = serde_json::to_vec(&snapshot).map_err(io::Error::other)?;
            self.replace(&raw, modified.filter(|_| failed))?;
            Some(digest(&raw))
        };
        let meta = fs::metadata(&self.path)?;
        let refused: Vec<_> = snapshot
            .refused
            .iter()
            .filter(|(provider, mark)| before.refused.get(*provider) != Some(*mark))
            .map(|(provider, mark)| (provider.clone(), mark.status))
            .collect();
        self.publish(Stored {
            stamp: Some((meta.modified()?, meta.len())),
            snapshot,
            hash,
        });
        for (provider, status) in refused {
            eprintln!("voiceNamesKeyRefused provider={provider} status={status}");
        }
        for (provider, id) in newly_gone {
            let holders = used
                .get(&provider)
                .and_then(|voices| voices.get(&id))
                .into_iter()
                .flatten()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(",");
            eprintln!("voiceGone provider={provider} id={id} agents={holders}");
        }
        Ok(failed)
    }

    fn replace(&self, raw: &[u8], modified: Option<SystemTime>) -> io::Result<()> {
        let tmp = self.path.with_extension(format!("{}.tmp", ids::hex(8)));
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp)?;
        let written = file
            .write_all(raw)
            .and_then(|()| modified.map_or(Ok(()), |time| file.set_modified(time)))
            .and_then(|()| file.sync_all())
            .and_then(|()| fs::rename(&tmp, &self.path));
        if written.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        written
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
        .chars()
        .take(16)
        .collect()
}

impl Sources {
    fn has_key(&self) -> bool {
        self.cartesia.is_some() || self.elevenlabs.is_some()
    }

    fn key_changed(&self, current: &Snapshot) -> bool {
        [(CARTESIA, &self.cartesia), (ELEVENLABS, &self.elevenlabs)]
            .into_iter()
            .any(|(provider, source)| {
                source.as_ref().is_some_and(|source| {
                    current.key_changed(provider, &voice_names::key_mark(&source.key))
                })
            })
    }

    fn fetch(&self, current: &Snapshot, used: &Used, retry: bool) -> (Snapshot, bool) {
        let mut fetched = Snapshot::default();
        let mut failed = false;
        let ids = |provider: &str| {
            used.get(provider)
                .into_iter()
                .flat_map(|voices| voices.keys().cloned())
        };
        if let Some(source) = &self.cartesia
            && !current.key_refused(CARTESIA, &voice_names::key_mark(&source.key))
        {
            match clarp_speech::cartesia::all_voices(&source.key, &source.endpoint) {
                Ok(rows) => {
                    let today: BTreeMap<_, _> = rows
                        .iter()
                        .filter_map(|row| {
                            let id = row["id"].as_str().filter(|id| !id.is_empty())?;
                            Some((id.to_owned(), CatalogueVoice::from_cartesia(row)))
                        })
                        .collect();
                    let mut listed: ProviderNames = rows
                        .iter()
                        .filter_map(|row| {
                            let id = row["id"].as_str().filter(|id| !id.is_empty())?;
                            let name = row["name"].as_str()?.trim();
                            (!name.is_empty()).then(|| (id.to_owned(), name.to_owned()))
                        })
                        .collect();
                    if !retry {
                        let missing = ids(CARTESIA).filter(|id| !today.contains_key(id)).collect();
                        let gone = lookup(&missing, &mut listed, CARTESIA, |id| {
                            clarp_speech::cartesia::voice_by_id(&source.key, &source.endpoint, id)
                                .map(|row| row["name"].as_str().unwrap_or("").trim().to_owned())
                        });
                        if let Ok(gone) = gone {
                            fetched.gone.insert(CARTESIA.into(), gone);
                        }
                    }
                    fetched.names.insert(CARTESIA.into(), listed);
                    fetched.catalogue.insert(CARTESIA.into(), today);
                }
                Err(LookupError::Http(status)) if voice_names::refuses_key(CARTESIA, status) => {
                    fetched
                        .refused
                        .insert(CARTESIA.into(), source.refusal(status));
                }
                Err(why) => {
                    eprintln!("voiceNamesFetchFail {CARTESIA}: {why}");
                    failed = true;
                }
            }
        }
        let eleven_ids: BTreeSet<_> = ids(ELEVENLABS)
            .filter(|id| clarp_kernel::voice_profile::elevenlabs_id_usable(Some(id)))
            .collect();
        if !retry
            && let Some(source) = &self.elevenlabs
            && !eleven_ids.is_empty()
            && !current.key_refused(ELEVENLABS, &voice_names::key_mark(&source.key))
        {
            let mut found = ProviderNames::new();
            let gone = lookup(&eleven_ids, &mut found, ELEVENLABS, |id| {
                clarp_speech::eleven_voice::voice_by_id(&source.key, &source.endpoint, id)
            });
            match gone {
                Ok(gone) => {
                    fetched.names.insert(ELEVENLABS.into(), found);
                    fetched.gone.insert(ELEVENLABS.into(), gone);
                }
                Err(status) => {
                    fetched
                        .refused
                        .insert(ELEVENLABS.into(), source.refusal(status));
                }
            }
        }
        (fetched, failed)
    }
}

impl Provider {
    fn refusal(&self, status: u16) -> Refusal {
        Refusal {
            key: voice_names::key_mark(&self.key),
            status,
        }
    }
}

fn lookup(
    used: &BTreeSet<String>,
    found: &mut ProviderNames,
    provider: &str,
    mut fetch_one: impl FnMut(&str) -> Result<String, LookupError>,
) -> Result<BTreeSet<String>, u16> {
    let mut gone = BTreeSet::new();
    for id in voice_names::lookups(used, found) {
        match fetch_one(id) {
            Ok(name) if !name.is_empty() => {
                found.insert(id.to_owned(), name);
            }
            Err(LookupError::Http(404)) => {
                gone.insert(id.to_owned());
            }
            Err(LookupError::Http(status))
                if provider == ELEVENLABS && voice_names::refuses_key(provider, status) =>
            {
                return Err(status);
            }
            Err(why) => eprintln!("voiceNamesLookupFail {provider} {id}: {why}"),
            Ok(_) => {}
        }
    }
    Ok(gone)
}

impl Mouth {
    /// Read the Host's published file once, then keep it current off the request path.
    pub async fn start_voice_names(self: &Arc<Self>) {
        let mouth = self.clone();
        match tokio::task::spawn_blocking(move || mouth.voice_names.read()).await {
            Ok(Ok(())) => {}
            Ok(Err(why)) => eprintln!("voiceNamesReadFail {why}"),
            Err(why) => eprintln!("voiceNamesWorkerFail {why}"),
        }
        if std::env::var("CLARP_VOICE_NAMES_WORKER").as_deref() == Ok("0") {
            return;
        }
        let mouth = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(voice_names::FIRST_AFTER).await;
            let mut first = true;
            let mut retry = false;
            let mut backoff = voice_names::Backoff::default();
            while let Some(mouth) = mouth.upgrade() {
                let result =
                    tokio::task::spawn_blocking(move || mouth.refresh_voice_names(first, retry))
                        .await;
                let failed = match result {
                    Ok(Ok(failed)) => failed,
                    Ok(Err(why)) => {
                        eprintln!("voiceNamesWorkerFail {why}");
                        false
                    }
                    Err(why) => {
                        eprintln!("voiceNamesWorkerFail {why}");
                        false
                    }
                };
                first = false;
                let (wait, retry_catalogue) = backoff.next_pass(failed);
                retry = retry_catalogue;
                tokio::time::sleep(wait).await;
            }
        });
    }

    fn refresh_voice_names(&self, first: bool, retry: bool) -> io::Result<bool> {
        let directory = self.directory();
        let owners = self.owners_from(&directory);
        let sources = Sources {
            cartesia: super::OwnerFile::key_from(Some(&owners), CARTESIA).map(|key| Provider {
                key,
                endpoint: self.cartesia_list_at(),
            }),
            elevenlabs: super::OwnerFile::key_from(Some(&owners), ELEVENLABS).map(|key| Provider {
                key,
                endpoint: self.eleven_at.clone(),
            }),
        };
        if first {
            self.voice_names.read()?;
            if !self.voice_names.start_due(&sources) {
                return Ok(false);
            }
        }
        if retry || !sources.has_key() {
            return self.voice_names.refresh(&sources, &Used::new(), retry);
        }

        let mut used = Used::new();
        for (holder, id) in crate::owner::texts_at(&owners, &["cartesia", "voices"]) {
            record(&mut used, CARTESIA, id, &holder);
        }
        let pool = owners
            .get("cartesia")
            .and_then(toml::Value::as_table)
            .and_then(|cartesia| cartesia.get("pool"))
            .and_then(toml::Value::as_array);
        for id in pool.into_iter().flatten().filter_map(toml::Value::as_str) {
            record(&mut used, CARTESIA, id.to_owned(), "");
        }
        let overrides = owners
            .get("tts")
            .and_then(|tts| tts.get("agents"))
            .and_then(toml::Value::as_table);
        for (holder, table) in overrides.into_iter().flatten() {
            for (provider, key) in [
                (CARTESIA, "cartesia_voice"),
                (ELEVENLABS, "elevenlabs_voice"),
            ] {
                if let Some(id) = table.get(key).and_then(toml::Value::as_str) {
                    record(&mut used, provider, id.trim().to_owned(), holder);
                }
            }
        }
        let mut collect = |raw: &str, holder: &str| {
            for (provider, id) in said::voice_map(Some(raw)) {
                if matches!(provider.as_str(), CARTESIA | ELEVENLABS) && !id.is_empty() {
                    record(&mut used, &provider, id, holder);
                }
            }
        };
        for member in directory.members.iter().chain(&directory.janitors) {
            let holder = if member.record.persona.is_empty() {
                &member.record.session
            } else {
                &member.record.persona
            };
            collect(&member.record.voice_id, holder);
        }
        let [roster, cartesia, gemini] = crate::owner::personas(&owners);
        for persona in directory.personas.listed(&clarp_kernel::personas::Owner {
            roster: &roster,
            cartesia: &cartesia,
            gemini: &gemini,
        }) {
            if let Some(raw) = persona["voice_id"].as_str() {
                let holder = persona["name"].as_str().unwrap_or_default();
                collect(raw, holder);
            }
        }
        self.voice_names.refresh(&sources, &used, false)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
#[path = "names_tests.rs"]
mod tests;
