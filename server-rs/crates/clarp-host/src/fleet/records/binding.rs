use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::*;

/// What was left with the Host of one kind: each key with what is under it.
pub type Left = Vec<(String, Vec<u8>)>;

/// The table of a kind of thing that is left with the Host (`FleetHandle::keep`): one of its
/// own, apart from every table the fleet keeps for itself.
pub fn shelf(kind: &str) -> String {
    format!("kept.{kind}")
}

pub(in crate::fleet) fn voice_or_contact(requested: String, contact: Option<&serde_json::Value>) -> String {
    if clarp_kernel::said::has_voice(Some(&requested)) {
        return requested;
    }
    let stored = contact.and_then(|row| row["voice_id"].as_str());
    if clarp_kernel::said::has_voice(stored) {
        return stored.unwrap_or_default().to_owned();
    }
    if requested.is_empty() {
        "{}".into()
    } else {
        requested
    }
}

pub(in crate::fleet) fn creation_picture(base64: &str) -> Result<Option<(Vec<u8>, String)>, NotMade> {
    personas::picture(base64).map_err(|why| {
        let why = match why {
            personas::AVATAR_TOO_LARGE => "avatar is too large".to_string(),
            personas::NO_PICTURE => creation_picture_error(base64),
            other => other.to_string(),
        };
        Told::new(400, "invalid avatar", why).into()
    })
}

// The creation route returns the reference interpreter's strict base64 errors.
// Successful input and the byte limit still go through the shared picture reader.
fn creation_picture_error(encoded: &str) -> String {
    if !encoded.is_ascii() {
        return "string argument should contain only ASCII characters".into();
    }
    let mut digits = 0;
    let mut padding = 0;
    for (at, byte) in encoded.bytes().enumerate() {
        let quartet = digits % 4;
        if byte == b'=' {
            if at == 0 {
                return "Leading padding not allowed".into();
            }
            if quartet == 1 {
                break;
            }
            padding += 1;
            if quartet == 0 || quartet + padding > 4 {
                return "Excess padding not allowed".into();
            }
        } else {
            if !byte.is_ascii_alphanumeric() && !matches!(byte, b'+' | b'/') {
                return "Only base64 data is allowed".into();
            }
            if padding != 0 {
                return if quartet + padding == 4 {
                    "Excess data after padding".into()
                } else {
                    "Discontinuous padding not allowed".into()
                };
            }
            digits += 1;
        }
    }
    if digits % 4 == 1 {
        return format!(
            "Invalid base64-encoded string: number of data characters ({digits}) cannot be 1 more than a multiple of 4"
        );
    }
    "Incorrect padding".into()
}

/// The name a persona's or an agent's own picture is kept under, by its digest. The Python
/// Host keeps each as a JPEG file, whatever is in it, and hands it out as one.
pub fn picture_name(digest: &str) -> String {
    format!("{digest}.jpg")
}

/// Another Host this one may write to: where it is, and the token it takes. The owner names
/// it; an agent then writes to an agent there by that name (`clarp-admin prompt --server`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Peer {
    pub url: String,
    pub token: String,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_id: String,
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Peer")
            .field("enabled", &self.enabled)
            .finish_non_exhaustive()
    }
}

fn enabled() -> bool {
    true
}

/// A registration of a push token, as a device asked for it.
#[derive(Debug, Clone, Default)]
pub struct PushRegistration {
    pub token: String,
    pub session: String,
    pub environment: String,
    pub platform: String,
    pub base_url: String,
    pub push_grant: String,
    /// The paired device that asks, with full scope. Empty: someone else.
    pub owner: String,
    pub provider: String,
    /// The ways an Android phone says it can hold a ring's conversation.
    pub modes: Vec<String>,
}

/// What became of a push to a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pushed {
    /// It went out.
    Sent,
    /// The push service said the token is dead.
    Dead,
    /// The phone took its leave to push back.
    GrantRevoked,
}

pub(crate) enum PersonaRemoval {
    Removed,
    Missing,
    InUse,
}

pub(crate) fn non_empty(text: &str) -> Option<String> {
    Some(text.trim().to_string()).filter(|text| !text.is_empty())
}

/// The backend an agent runs on. One bound to a provider of its own runs on a bound backend
/// of its own, and never on the machine's: where its binding cannot be used (it names half of one,
/// or mismatches its backend) it is not run at all.
pub(crate) fn backend_of(record: &AgentRecord) -> Result<Arc<dyn clarp_backend::Backend>, String> {
    match record.binding() {
        Ok(Some(AgentBinding::Codex(own))) => return Ok(clarp_backend::codex_bound(own)),
        Ok(Some(AgentBinding::Agy(own))) => return Ok(clarp_backend::agy_acp_bound(own)),
        Ok(None) => {}
        Err(why) => return Err(format!("agent {}: {why}", record.session)),
    }
    if record.backend == clarp_backend::LEGACY_AGY {
        return Ok(clarp_backend::legacy_agy());
    }
    clarp_backend::by_id(&record.backend)
        .ok_or_else(|| format!("this Host has no backend named `{}`", record.backend))
}

/// Whether a turn of an agent with this binding may start: none, or a usable one whose
/// provider configuration validates cleanly. `Err`: the words of a provider mismatch the turn
/// ends with, started nowhere.
pub(crate) fn admitted(binding: &Result<Option<AgentBinding>, String>) -> Result<(), String> {
    match binding {
        Ok(None) => Ok(()),
        Ok(Some(own)) => own.admits(),
        Err(why) => Err(why.clone()),
    }
}

/// Whether an agent of this tool may be bound to the given Codex or Antigravity home and
/// provider: matching backend, both halves well formed, not both set at once, and a home that is
/// a directory. `Err`: `(code, why)` in words for whoever asked. The config file (`config.toml`
/// or `provider.toml`) is validated fail-closed when a turn starts, not here: it may be put right
/// after the agent is made.
pub(crate) fn check_binding(
    backend: &str,
    codex_home: &str,
    codex_provider: &str,
    agy_home: &str,
    agy_provider: &str,
) -> Result<(), (&'static str, String)> {
    let has_codex = !codex_home.is_empty() || !codex_provider.is_empty();
    let has_agy = !agy_home.is_empty() || !agy_provider.is_empty();
    if has_codex && has_agy {
        return Err((
            "invalid_provider",
            "codex and agy provider bindings cannot be set together".into(),
        ));
    }
    if has_codex {
        if backend != "codex" {
            return Err((
                "invalid_codex_provider",
                "codex_home and codex_provider are for Codex agents only".into(),
            ));
        }
        let own = clarp_backend::own_provider::OwnProvider::new(codex_home, codex_provider)
            .map_err(|why| ("invalid_codex_provider", why))?;
        if !own.home.is_dir() {
            return Err((
                "invalid_codex_provider",
                "codex_home is not a directory".into(),
            ));
        }
        return Ok(());
    }
    if has_agy {
        if backend != clarp_backend::agy_acp::ID {
            return Err((
                "invalid_agy_provider",
                "agy_home and agy_provider are for agy-acp agents only".into(),
            ));
        }
        let own = clarp_backend::own_provider::AgyOwnProvider::new(agy_home, agy_provider)
            .map_err(|why| ("invalid_agy_provider", why))?;
        if !own.home.is_dir() {
            return Err(("invalid_agy_provider", "agy_home is not a directory".into()));
        }
    }
    Ok(())
}

/// The binding to a provider of its own, and the choice of cloud speech, an agent is made or
/// started again with: what the request says, else what it had.
pub(in crate::fleet) fn bound_as(
    request: &CreateAgentRequest,
    backend: &str,
    before: Option<&AgentRecord>,
) -> Result<(String, String, String, String, Option<bool>), NotMade> {
    let kept = |said: &Option<String>, had: Option<&String>| match said {
        Some(said) => said.trim().to_string(),
        None => had.cloned().unwrap_or_default(),
    };
    let codex_home = kept(&request.codex_home, before.map(|had| &had.codex_home));
    let codex_provider = kept(
        &request.codex_provider,
        before.map(|had| &had.codex_provider),
    );
    let agy_home = kept(&request.agy_home, before.map(|had| &had.agy_home));
    let agy_provider = kept(&request.agy_provider, before.map(|had| &had.agy_provider));
    let cloud_speech = request
        .cloud_speech
        .or_else(|| before.and_then(|had| had.cloud_speech));
    if !codex_home.is_empty()
        || !codex_provider.is_empty()
        || !agy_home.is_empty()
        || !agy_provider.is_empty()
    {
        check_binding(
            backend,
            &codex_home,
            &codex_provider,
            &agy_home,
            &agy_provider,
        )
        .map_err(|(code, why)| Told::new(400, code, why))?;
    }
    Ok((
        codex_home,
        codex_provider,
        agy_home,
        agy_provider,
        cloud_speech,
    ))
}
