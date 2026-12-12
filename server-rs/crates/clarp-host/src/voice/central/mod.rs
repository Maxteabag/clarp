//! Managed speech is a distinct engine. Its credential never enters the
//! owner's BYOK table, provider environment, profiles, or app responses.

mod live;
pub(crate) use live::LiveLease;
mod routes;
mod settings;
mod store;
mod worker;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use clarp_speech::speak::{Line, Mute, Speaker};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use settings::Settings;
use store::Link;

pub(crate) use clarp_kernel::voice_profile::CENTRAL as ENGINE;
pub(crate) use routes::{allowed, preview_error, routes};

type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Error {
    Origin,
    Voice,
    Storage,
    Claim,
    Conflict,
    Revoked,
    Pending,
    Quota,
    Entitlement,
    Duplicate,
    Busy,
    Upstream,
}

impl Error {
    fn code(self) -> &'static str {
        match self {
            Self::Origin => "audio_central_untrusted_origin",
            Self::Voice => "audio_central_invalid_voice",
            Self::Storage => "audio_central_storage_error",
            Self::Claim => "audio_central_invalid_claim",
            Self::Conflict => "audio_central_disconnect_first",
            Self::Revoked => "audio_central_revoked",
            Self::Pending => "audio_central_disconnect_pending",
            Self::Quota => "audio_central_quota",
            Self::Entitlement => "audio_central_subscription_inactive",
            Self::Duplicate => "audio_central_generation_already_used",
            Self::Busy => "audio_central_rate_limited",
            Self::Upstream => "audio_central_unavailable",
        }
    }
}

pub(crate) struct Central {
    settings: Result<Settings>,
    computer: String,
    dir: PathBuf,
    // Only blocking workers take the fence. Concurrent lines can speak,
    // but no credential replacement or revocation races an in-flight charge.
    fence: RwLock<()>,
    available: AtomicBool,
    revision: AtomicU64,
}

impl Central {
    pub(super) fn open(dir: PathBuf, computer: String) -> Arc<Self> {
        let this = Self {
            settings: Settings::load(),
            computer,
            dir,
            fence: RwLock::new(()),
            available: AtomicBool::new(false),
            revision: AtomicU64::new(0),
        };
        let active = this
            .link()
            .is_ok_and(|l| l.is_some_and(|l| !l.disconnecting));
        this.available.store(active, Ordering::Release);
        Arc::new(this)
    }

    fn settings(&self) -> Result<&Settings> {
        self.settings.as_ref().map_err(|e| *e)
    }

    pub(crate) fn model(&self) -> Option<&str> {
        self.settings().ok().map(|s| s.model.as_str())
    }

    pub(crate) fn preview_scope(&self) -> String {
        self.settings().map_or_else(
            |_| String::new(),
            |settings| {
                format!(
                    "{}:{}:{}",
                    settings.origin, settings.provider, settings.language
                )
            },
        )
    }

    pub(crate) fn available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }

    pub(super) fn apply(
        &self,
        mut view: clarp_kernel::voice_profile::HostView,
    ) -> clarp_kernel::voice_profile::HostView {
        if view.voices.provider == ENGINE
            || view.voices.agents.iter().any(|(_, entry)| {
                entry
                    .iter()
                    .any(|(key, value)| key == "provider" && value == ENGINE)
            })
        {
            view.central_model = self.model().map(str::to_owned);
            if self.available() {
                view.keys.push(ENGINE.into());
            }
        }
        view
    }

    pub(crate) fn project(&self, mut result: Value) -> Value {
        let Ok(settings) = self.settings() else {
            return result;
        };
        let model = &settings.model;
        let selected = result["provider"] == ENGINE;
        let available = self.available();
        if selected && result.get("voice_available").is_some() {
            result["voice_available"] = json!(available);
        }
        if let Some(rows) = result["providers"].as_array_mut() {
            rows.push(json!({
                "id": ENGINE, "name":"Pod Voice", "description":model, "ai_generated":true, "kind":"cloud",
                "custom":false, "supports_preview":true, "allows_custom_voice":false,
                "available":available, "installed":true, "selected":selected, "fallback":false,
                "can_fallback":false, "streaming":false, "error":null,
                "voices":[{
                    "id":model, "name":model, "provider":ENGINE, "current":selected,
                    "language":settings.language, "description":settings.provider, "ai_generated":true, "taken_by":null,
                    "preview_url":format!("/voice-preview?provider={ENGINE}&id={model}")
                }]
            }));
        }
        result
    }

    fn link(&self) -> Result<Option<Link>> {
        let settings = self.settings()?;
        let link = store::read(&self.dir)?;
        if let Some(link) = &link
            && !link.valid(&settings.origin, &self.computer)
        {
            return Err(Error::Conflict);
        }
        Ok(link)
    }

    fn persist(&self, link: Option<&Link>) -> Result<()> {
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.available.store(false, Ordering::Release);
        store::save(&self.dir, link)?;
        self.available
            .store(link.is_some_and(|l| !l.disconnecting), Ordering::Release);
        Ok(())
    }

    fn claim(&self, code: &str, origin: &str) -> Result<Value> {
        let settings = self.settings()?;
        if !settings.matches(origin) {
            return Err(Error::Origin);
        }
        if !store::valid_computer(&self.computer) {
            return Err(Error::Storage);
        }
        if code.len() > 1024 || !code.starts_with("clm1.") || !code.is_ascii() {
            return Err(Error::Claim);
        }
        let _exclusive = self.fence.write().map_err(|_| Error::Storage)?;
        let hash = format!("{:x}", Sha256::digest(code));
        let connected = |link: &Link| {
            json!({
                "connected": true, "computer_id": self.computer, "account_id": link.account,
                "restart_scheduled": false
            })
        };
        if let Some(old) = self.link()? {
            if old.disconnecting || code.split('.').nth(1) != Some(old.account.as_str()) {
                return Err(Error::Conflict);
            }
            if old.claim_hash == hash {
                self.check(&old)?;
                return Ok(connected(&old));
            }
        }
        let link = worker::claim(settings, &self.computer, code, hash)?;
        if let Err(error) = self.persist(Some(&link)) {
            // The one-use code has been consumed. Do not replay it or
            // report a connection that cannot survive a restart.
            let _ = worker::revoke(&link);
            return Err(error);
        }
        Ok(connected(&link))
    }

    fn check(&self, link: &Link) -> Result<()> {
        if link.disconnecting {
            return Err(Error::Pending);
        }
        let checked = worker::usage(link);
        if checked == Err(Error::Revoked) {
            self.persist(None)?;
        }
        checked
    }

    fn status(&self, selected: bool) -> Result<Value> {
        let _exclusive = self.fence.write().map_err(|_| Error::Storage)?;
        let checked = match self.link() {
            Ok(Some(link)) => self.check(&link),
            other => {
                self.available.store(false, Ordering::Release);
                other.map(|_| ())
            }
        };
        Ok(json!({
            "configured": self.available(), "selected": selected,
            "url": self.settings().map_or("", |s| s.origin.as_str()),
            "model": self.model().unwrap_or(""),
            "error": checked.err().map(Error::code),
        }))
    }

    fn disconnect(&self) -> Result<Value> {
        let _exclusive = self.fence.write().map_err(|_| Error::Storage)?;
        if let Some(mut link) = self.link()? {
            link.disconnecting = true;
            self.persist(Some(&link))?;
            worker::revoke(&link)?;
            self.persist(None)?;
        }
        Ok(json!({"connected":false, "restart_scheduled":false}))
    }

    pub(super) fn speaker(self: &Arc<Self>, purpose: String) -> Box<dyn Speaker> {
        Box::new(Managed {
            central: self.clone(),
            revision: self.revision.load(Ordering::Acquire),
            purpose,
        })
    }

    fn synthesize(&self, revision: u64, purpose: &str, line: Line<'_>) -> Result<Vec<u8>> {
        let settings = self.settings()?;
        if line.voice != settings.model
            || line.text.trim().is_empty()
            || line.text.chars().count() > 4_000
            || (settings.provider == "google" && line.text.len() > 5_000)
        {
            return Err(Error::Voice);
        }
        let guard = self.fence.read().map_err(|_| Error::Storage)?;
        // A queued speaker must never charge an account claimed after it was created.
        if !self.available() || revision != self.revision.load(Ordering::Acquire) {
            return Err(Error::Revoked);
        }
        let link = self
            .link()?
            .filter(|link| !link.disconnecting)
            .ok_or(Error::Revoked)?;
        // Turn line IDs are durable. Previews have no line ID, so scope
        // their content key to the requesting session and configured voice.
        let mut digest = Sha256::new();
        for field in [
            link.computer.as_str(),
            &link.account,
            purpose,
            &settings.provider,
            &settings.model,
            &settings.language,
            line.text,
        ] {
            digest.update((field.len() as u64).to_be_bytes());
            digest.update(field.as_bytes());
        }
        let key = format!("{:x}", digest.finalize());
        let result = worker::speak(&link, settings, line.text, &key);
        drop(guard);
        if matches!(result, Err(Error::Revoked)) {
            let _exclusive = self.fence.write().map_err(|_| Error::Storage)?;
            if self
                .link()?
                .is_some_and(|current| current.credential == link.credential)
            {
                self.persist(None)?;
            }
        }
        result
    }
}

struct Managed {
    central: Arc<Central>,
    revision: u64,
    purpose: String,
}

impl Speaker for Managed {
    fn speak(&self, line: Line<'_>, sink: &mut dyn FnMut(&[u8])) -> std::result::Result<u64, Mute> {
        let bytes = self
            .central
            .synthesize(self.revision, &self.purpose, line)
            .map_err(|error| Mute::Failed {
                why: error.code().to_owned(),
                begun: false,
            })?;
        sink(&bytes);
        Ok(bytes.len() as u64)
    }
}
