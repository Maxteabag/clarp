//! Stored quota records, rollout scanning, and keyed login digests.

use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::UNIX_EPOCH;

use clarp_kernel::quota::{self, Kept, Login};
use clarp_kernel::standing::Standing;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::fleet::FleetHandle;
use super::{CLAUDE, KEY, KIND, TAIL, With};

/// What the desk has in hand.
#[derive(Default)]
pub(super) struct Known {
    /// What is kept of each tool's account, by the tool's name, once it was read.
    kept: BTreeMap<String, Kept>,
    /// The key that logins are named with, once it was read or drawn.
    key: Option<Vec<u8>>,
    /// The word there is of the Claude account, once it was read.
    standing: Option<Standing>,
}

impl Known {
    /// What is kept of a tool's account: read from the fleet the first time. `None` where
    /// the fleet cannot be asked: nothing is known then, and nothing may be written over.
    pub(super) async fn of(&mut self, fleet: &FleetHandle, tool: &str) -> Option<Kept> {
        if let Some(kept) = self.kept.get(tool) {
            return Some(kept.clone());
        }
        let written = fleet.kept(KIND, tool.to_string()).await.ok()?;
        let read = written.and_then(|bytes| serde_json::from_slice::<Kept>(&bytes).ok());
        let kept = read.unwrap_or_default();
        self.kept.insert(tool.to_string(), kept.clone());
        Some(kept)
    }

    pub(super) async fn keep(&mut self, fleet: &FleetHandle, tool: &str, kept: Kept) {
        if let Ok(written) = serde_json::to_vec(&kept) {
            fleet.keep_said(KIND, tool.to_string(), Some(written)).await;
        }
        self.kept.insert(tool.to_string(), kept);
    }

    /// The word there is of the Claude account: read from the fleet the first time. `None`
    /// where the fleet cannot be asked.
    pub(super) async fn standing(&mut self, fleet: &FleetHandle) -> Option<Standing> {
        if let Some(kept) = &self.standing {
            return Some(kept.clone());
        }
        let written = fleet.kept(KIND, CLAUDE.to_string()).await.ok()?;
        let read = written.and_then(|bytes| serde_json::from_slice::<Standing>(&bytes).ok());
        let kept = read.unwrap_or_default();
        self.standing = Some(kept.clone());
        Some(kept)
    }

    pub(super) async fn keep_standing(&mut self, fleet: &FleetHandle, kept: Standing) {
        if let Ok(written) = serde_json::to_vec(&kept) {
            fleet
                .keep_said(KIND, CLAUDE.to_string(), Some(written))
                .await;
        }
        self.standing = Some(kept);
    }

    /// The account Claude Code is on, named with this Host's key. `None`: it is on no login
    /// that holds (none, or one that ran out), nothing in its files says whose it is, or
    /// there is no key yet and none is to be drawn.
    pub(super) async fn claude_account(&mut self, with: With<'_>, draw: bool) -> Option<String> {
        let file = clarp_backend::by_id(CLAUDE)?.login_file(with.home)?;
        let key = self.key(with.fleet, draw).await?;
        let now_ms = with.now_ms;
        let read = tokio::task::spawn_blocking(move || {
            // A login that is there and has not run out, as the Python Host asks for one.
            let (there, expires_ms) = crate::logins::credential(CLAUDE, &file);
            if !there || (expires_ms != 0 && expires_ms <= now_ms) {
                return None;
            }
            claude_marker(file.parent()?)
        });
        let marker = read.await.ok().flatten()?;
        let named = format!("claude-account\0{marker}");
        Some(name_of(&key, "claude-account", &named))
    }

    /// The key that logins are named with: read from the fleet the first time, and drawn
    /// where there is none and one is wanted (`draw`).
    pub(super) async fn key(&mut self, fleet: &FleetHandle, draw: bool) -> Option<Vec<u8>> {
        if self.key.is_none() {
            self.key = match fleet.kept(KIND, KEY.to_string()).await.ok()? {
                None if draw => {
                    let key = crate::ids::hex(32).into_bytes();
                    let kept = fleet.keep(KIND, KEY.to_string(), Some(key.clone()));
                    kept.await.ok()?;
                    Some(key)
                }
                read => read,
            };
        }
        self.key.clone()
    }

    /// The login a tool is on, named with this Host's key. `None`: the tool is on no login
    /// that has an account's windows (no file, a key of the provider's in place of a login,
    /// no account in it), or there is no key yet and none is to be drawn (nothing was ever
    /// kept then, nothing is shown, and no login is read).
    pub(super) async fn login(&mut self, with: With<'_>, tool: &str, draw: bool) -> Option<Named> {
        let file = clarp_backend::by_id(tool)?.login_file(with.home)?;
        let key = self.key(with.fleet, draw).await?;
        let read = tokio::task::spawn_blocking(move || {
            let written = std::fs::metadata(&file).and_then(|of| of.modified()).ok()?;
            let since = written.duration_since(UNIX_EPOCH).ok()?;
            Some((std::fs::read(&file).ok()?, since.as_millis() as i64))
        });
        let (bytes, since_ms) = read.await.ok().flatten()?;
        named(&bytes, &key, since_ms)
    }
}

/// An id nobody has, after its prefix.
pub(super) fn drawn(prefix: &str) -> String {
    format!("{prefix}{}", crate::ids::uuid())
}

/// What Codex wrote of its account's limits in the newest record of a session's rollout, as
/// its reader reads it, and when it was written.
pub(super) async fn written_in(home: &Path, session: &str) -> Option<(Value, i64)> {
    if session.is_empty() {
        return None;
    }
    let sessions = crate::past::codex_home(home).join("sessions");
    let named = session.to_string();
    let read = tokio::task::spawn_blocking(move || {
        let rollout = clarp_backend::past::codex_rollout(&sessions, &named)?;
        newest_record(&rollout)
    });
    let (record, written_ms) = read.await.ok().flatten()?;
    let snapshot = clarp_backend::limits::codex(&json!({ "rate_limit": record })).ok()?;
    Some((snapshot, written_ms))
}

/// When a turn that completed is taken to have completed: when it ended, no later than now,
/// and after the word of its account's windows it gave in the turn, where it gave one (that
/// word no later than now). A turn ends at its tool's own end line (issue 750), which can come
/// in the same millisecond as that word: the word was still said before the turn was over.
pub(super) fn completed_at(ended_ms: i64, its_word_ms: Option<i64>, now_ms: i64) -> i64 {
    let at_ms = ended_ms.min(now_ms);
    its_word_ms.map_or(at_ms, |said| at_ms.max(said + 1))
}

/// Whether a record is taken, and as seen when. It is taken as seen when it was written,
/// and no later than now, whatever the clocks say. Not taken: a record written before the
/// login file was (it is of the login before, which nobody can name now), and one that is
/// no newer than the newest one kept (a turn that wrote none of its own leaves the turn
/// before's as the newest of its rollout, and a Host that starts again reads the last turn
/// of every agent once more).
pub(super) fn taken(written_ms: i64, login_since_ms: i64, kept_ms: Option<i64>, now_ms: i64) -> Option<i64> {
    let at_ms = written_ms.min(now_ms);
    let of_this_login = written_ms >= login_since_ms;
    let newer = kept_ms.is_none_or(|kept| at_ms > kept);
    (of_this_login && newer).then_some(at_ms)
}

/// The newest record of limits in a rollout, and when it was written, in milliseconds: read
/// from the end of the file.
pub(super) fn newest_record(rollout: &Path) -> Option<(Value, i64)> {
    let mut file = std::fs::File::open(rollout).ok()?;
    let size = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(size.saturating_sub(TAIL))).ok()?;
    let mut tail = Vec::new();
    file.take(TAIL).read_to_end(&mut tail).ok()?;
    // Where the tail begins inside a line, the rest of that line is no line: it is not one
    // of the records, and is passed over as every line that is none.
    let text = String::from_utf8_lossy(&tail);
    text.lines().rev().find_map(record_of)
}

/// The record of limits in a line of a rollout, where the line is a count of tokens that
/// has one, and when the line was written.
pub(super) fn record_of(line: &str) -> Option<(Value, i64)> {
    if !line.contains("\"rate_limits\"") {
        return None;
    }
    let row: Value = serde_json::from_str(line).ok()?;
    let payload = &row["payload"];
    if row["type"] != "event_msg" || payload["type"] != "token_count" {
        return None;
    }
    let record = payload.get("rate_limits").filter(|said| said.is_object())?;
    let written_ms = quota::from_text(row["timestamp"].as_str()?)?;
    Some((record.clone(), written_ms))
}

/// A login, named: which login it is, whose account, and since when the file says so.
pub(super) struct Named {
    pub(super) generation: String,
    pub(super) account: String,
    pub(super) since_ms: i64,
}

impl Named {
    pub(super) fn login(&self) -> Login<'_> {
        Login {
            generation: &self.generation,
            account: Some(&self.account),
        }
    }
}

/// A login file's login, named with a key: as the Python Host names one
/// (`backend_usage_store._codex_identity`), with this Host's own key. The login of a
/// ChatGPT account only: a key of the provider's has no such windows.
pub(super) fn named(login_file: &[u8], key: &[u8], since_ms: i64) -> Option<Named> {
    let read: Value = serde_json::from_slice(login_file).ok()?;
    if read["auth_mode"] != "chatgpt" {
        return None;
    }
    let said = |name: &str| {
        let text = read["tokens"][name].as_str().unwrap_or("").trim();
        (!text.is_empty()).then_some(text)
    };
    let (token, account) = (said("access_token")?, said("account_id")?);
    Some(Named {
        generation: name_of(key, "auth", &format!("auth\0{account}\0{token}")),
        account: name_of(key, "account", &format!("account\0{account}")),
        since_ms,
    })
}

/// A name for something of a login that says nothing of it: its kind, and a keyed digest of
/// what it is.
pub(super) fn name_of(key: &[u8], kind: &str, what: &str) -> String {
    let digest: String = keyed(key, what.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{kind}-{}", &digest[..24])
}

/// What tells one Claude account from another across renewals of its login, as the Python
/// Host finds it (`_claude_account_marker`): who Claude Code's own file says is logged in
/// (the account, its organization, the address, the last without its capitals); else the
/// profile that is in place, where profiles are kept; else what the login file itself says
/// of them. Never a token. `config` is Claude Code's own directory.
pub(super) fn claude_marker(config: &Path) -> Option<String> {
    let read =
        |file: &Path| -> Option<Value> { serde_json::from_slice(&std::fs::read(file).ok()?).ok() };
    let who = |said: &Value, by: &str| -> Option<String> {
        let part = |name: &str| said[name].as_str().unwrap_or("").trim().to_string();
        let (account, organization) = (part("accountUuid"), part("organizationUuid"));
        let address = part("emailAddress").to_lowercase();
        let any = !(account.is_empty() && organization.is_empty() && address.is_empty());
        any.then(|| format!("{by}:{account}\0{organization}\0{address}"))
    };
    let named = std::env::var_os("CLAUDE_CONFIG_FILE").filter(|named| !named.is_empty());
    let mut files: Vec<std::path::PathBuf> = named.map(Into::into).into_iter().collect();
    files.push(config.join(".claude.json"));
    files.extend(config.parent().map(|above| above.join(".claude.json")));
    let logged_in = files.iter().filter_map(|file| read(file));
    let by_its_file = logged_in
        .filter(|said| said["oauthAccount"].is_object())
        .find_map(|said| who(&said["oauthAccount"], "oauth"));
    let by_profile = || {
        let profile = std::fs::read_to_string(config.join("profiles/.current_profile")).ok()?;
        let profile = profile.trim();
        (!profile.is_empty()).then(|| format!("profile:{profile}"))
    };
    let by_login = || {
        who(
            &read(&config.join(".credentials.json"))?["claudeAiOauth"],
            "cred",
        )
    };
    by_its_file.or_else(by_profile).or_else(by_login)
}

/// HMAC-SHA-256 (RFC 2104) of a message under a key.
pub(super) fn keyed(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |with: u8| block.map(|byte| byte ^ with);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    let outer = Sha256::new().chain_update(pad(0x5c)).chain_update(inner);
    outer.finalize().into()
}
