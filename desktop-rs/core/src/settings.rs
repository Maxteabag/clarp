//! Durable user settings: one JSON object in the user config directory,
//! standing in for the C++ client's QSettings keys (same key names).
//! `CLARP_SETTINGS=off` keeps settings in memory only (tests, probes).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use crate::{prefs, reading_theme};
use beauty_compiler::Verified;
use fancy_regex::Regex;
use serde_json::{Map, Value};

/// Exactly what the user was offered to replace. A new selection,
/// another theme's overrides and unrelated edits do not invalidate it.
#[derive(Debug, PartialEq)]
pub struct StudioSnapshot {
    document: Option<Value>,
    overrides: [Option<Value>; 2],
}

const OVERRIDE_KEYS: [&str; 2] = [prefs::COLOR_OVERRIDES_KEY, prefs::FONT_OVERRIDES_KEY];

impl StudioSnapshot {
    fn from_values(values: &Map<String, Value>) -> Self {
        Self {
            document: values.get(reading_theme::CUSTOM_KEY).cloned(),
            overrides: OVERRIDE_KEYS.map(|key| values.get(key)?.get(reading_theme::CUSTOM_ID).cloned()),
        }
    }

    pub fn has_overrides(&self) -> bool {
        self.overrides.iter().any(Option::is_some)
    }
}

/// A live preference editor owns only the field it last wrote. A file
/// reload can replace the window's settings while the editor is still open.
#[derive(Debug)]
pub struct PreferenceEdit {
    spec: prefs::Spec,
    theme: String,
    before: Option<Value>,
    expected: Option<Value>,
    document: Option<Value>,
}

impl PreferenceEdit {
    pub fn new(settings: &Settings, spec: &prefs::Spec, theme: &str) -> Self {
        let before = prefs::stored(settings, spec, theme);
        let mut edit = Self {
            spec: *spec, theme: theme.into(), expected: before.clone(), before, document: None,
        };
        if edit.custom() {
            edit.document = settings.get(reading_theme::CUSTOM_KEY).cloned();
        }
        edit
    }

    pub fn is_current(&self, settings: &Settings) -> bool {
        self.matches(settings.values())
    }

    pub fn spec(&self) -> &prefs::Spec {
        &self.spec
    }

    pub fn theme(&self) -> &str {
        &self.theme
    }

    fn custom(&self) -> bool {
        self.spec.scope != prefs::Scope::Global && self.theme == reading_theme::CUSTOM_ID
    }

    fn matches(&self, values: &Map<String, Value>) -> bool {
        let current = values.get(self.spec.key);
        let field = match self.spec.scope {
            prefs::Scope::Global => current,
            prefs::Scope::Theme { field } => current.and_then(|v| v.get(&self.theme)?.get(field)),
        };
        field == self.expected.as_ref()
            && (!self.custom() || self.document.as_ref() == values.get(reading_theme::CUSTOM_KEY))
    }

    pub(crate) fn studio(&self) -> Result<Option<Verified>, String> {
        if self.custom() {
            return Settings::validate_studio(self.document.as_ref().ok_or_else(stale_edit)?).map(Some);
        }
        Ok(None)
    }

    pub(crate) fn write(&mut self, settings: &mut Settings, raw: Option<Value>, studio: Option<Verified>) -> Result<(), String> {
        settings.update(|_, current| {
            if !self.matches(current) {
                return Err(stale_edit());
            }
            let key = self.spec.key;
            match self.spec.scope {
                prefs::Scope::Global => replace(current, key, raw.clone()),
                prefs::Scope::Theme { field } => {
                    let mut themes = current.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
                    let mut entry = themes.get(&self.theme).and_then(Value::as_object).cloned().unwrap_or_default();
                    replace(&mut entry, field, raw.clone());
                    replace(&mut themes, &self.theme, (!entry.is_empty()).then_some(Value::Object(entry)));
                    replace(current, key, (!themes.is_empty()).then_some(Value::Object(themes)));
                    if key == prefs::COLOR_OVERRIDES_KEY && let Some(studio) = studio {
                        Settings::check_custom_colors(&studio, current)?;
                    }
                }
            }
            Ok(None)
        })?;
        self.expected = raw;
        Ok(())
    }

    pub fn reset(&mut self, settings: &mut Settings) -> Result<(), String> {
        self.write(settings, None, self.studio()?)
    }

    /// Escape without a successful change has nothing to restore.
    pub fn cancel(&mut self, settings: &mut Settings) -> Result<bool, String> {
        if self.expected == self.before {
            return Ok(false);
        }
        self.write(settings, self.before.clone(), self.studio()?)?;
        Ok(true)
    }
}

fn stale_edit() -> String {
    // i18n: Settings, a different window changed the preference while its editor was open
    crate::tr!("The theme or setting changed. Reopen the editor to use the new value.")
}

/// The picker previews both family and size without writing either.
#[derive(Debug)]
pub struct FontEdit {
    theme: String,
    before: Option<Value>,
    document: Option<Value>,
}

impl FontEdit {
    pub fn new(settings: &Settings, theme: &str) -> Self {
        Self {
            theme: theme.into(),
            before: settings.get(prefs::FONT_OVERRIDES_KEY).and_then(|v| v.get(theme)).cloned(),
            document: settings.get(reading_theme::CUSTOM_KEY).filter(|_| theme == reading_theme::CUSTOM_ID).cloned(),
        }
    }

    pub fn is_current(&self, settings: &Settings) -> bool {
        self.matches(settings.values())
    }

    fn matches(&self, values: &Map<String, Value>) -> bool {
        self.before.as_ref() == values.get(prefs::FONT_OVERRIDES_KEY).and_then(|v| v.get(&self.theme))
            && (self.theme != reading_theme::CUSTOM_ID
                || self.document.is_some() && self.document.as_ref() == values.get(reading_theme::CUSTOM_KEY))
    }

    pub fn commit(&self, settings: &mut Settings, value: Option<&reading_theme::FontOverride>) -> Result<(), String> {
        if let Some(document) = &self.document {
            Settings::validate_studio(document)?;
        }
        settings.update(|_, current| {
            if !self.matches(current) {
                return Err(stale_edit());
            }
            let key = prefs::FONT_OVERRIDES_KEY;
            let fonts = reading_theme::with_font_override(current.get(key), &self.theme, value);
            if fonts.as_object().is_some_and(Map::is_empty) {
                current.remove(key);
            } else {
                current.insert(key.into(), fonts);
            }
            Ok(None)
        })
    }
}

#[derive(Debug, Default)]
pub struct Settings {
    path: Option<PathBuf>,
    values: Map<String, Value>,
    revision: u64,
    // A save can adopt another window's theme before the file watcher runs.
    pending_theme: BTreeSet<String>,
}

impl Settings {
    pub fn in_memory() -> Self {
        Self::default()
    }

    pub fn at(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let values = Self::read(&path).unwrap_or_default();
        Self { path: Some(path), values, revision: 1, ..Self::default() }
    }

    /// The user's settings, honouring `CLARP_SETTINGS` (a path, or `off`).
    pub fn user() -> Self {
        match std::env::var("CLARP_SETTINGS") {
            Ok(value) if value == "off" => Self::in_memory(),
            Ok(value) if !value.is_empty() => Self::at(value),
            _ => match config_home() {
                Some(config) => Self::at(config.join("MaxTeaBag").join("ClarpRust").join("settings.json")),
                None => Self::in_memory(),
            },
        }
    }

    /// The file the settings are kept in (None in memory).
    pub fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    /// Reads the file again (someone edited it, or another window saved):
    /// the keys whose values changed, or why the file cannot be read. A
    /// file that is not a JSON object keeps the current values.
    pub fn reload(&mut self) -> Result<Vec<String>, String> {
        let Some(path) = self.path() else { return Ok(Vec::new()) };
        let fresh = Self::read(path)?;
        let mut changed = std::mem::take(&mut self.pending_theme);
        changed.extend(fresh.keys().chain(self.values.keys())
            .filter(|k| fresh.get(*k) != self.values.get(*k)).cloned());
        if !changed.is_empty() {
            self.adopt(fresh, None);
        }
        Ok(changed.into_iter().collect())
    }

    pub fn has_pending_theme(&self) -> bool {
        !self.pending_theme.is_empty()
    }

    fn adopt(&mut self, fresh: Map<String, Value>, studio: Option<Verified>) {
        let key = reading_theme::CUSTOM_KEY;
        if let Some(verified) = studio {
            Self::publish_studio(verified);
        } else if self.values.get(key) != fresh.get(key) {
            // Invalid hand edits keep the last verified theme. The watcher
            // reports the error with the other preference problems.
            let _ = reading_theme::restore(fresh.get(key));
        }
        self.values = fresh;
        self.revision = self.revision.wrapping_add(1);
    }

    fn read(path: &Path) -> Result<Map<String, Value>, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::from("{}"),
            Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
        };
        match serde_json::from_str::<Value>(&text) {
            Ok(Value::Object(fresh)) => Ok(fresh),
            Ok(_) => Err(format!("{} is not a JSON object; keeping the settings as they were", path.display())),
            Err(error) => Err(format!("{} is not valid JSON ({error}); keeping the settings as they were", path.display())),
        }
    }

    /// Monotonic counter bumped whenever any key changes via `set`, `remove`,
    /// or `reload`, allowing hot paths to cache settings lookups in O(1).
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Every stored value.
    pub fn values(&self) -> &Map<String, Value> {
        &self.values
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.values.get(key)
    }

    pub fn string(&self, key: &str, fallback: &str) -> String {
        self.get(key).and_then(Value::as_str).unwrap_or(fallback).to_owned()
    }

    pub fn boolean(&self, key: &str, fallback: bool) -> bool {
        self.get(key).and_then(Value::as_bool).unwrap_or(fallback)
    }

    pub fn integer(&self, key: &str, fallback: i64) -> i64 {
        self.get(key).and_then(Value::as_i64).unwrap_or(fallback)
    }

    pub fn studio_snapshot(&self) -> StudioSnapshot {
        StudioSnapshot::from_values(&self.values)
    }

    /// Install the exact draft shown in Studio. A concurrent replacement
    /// returns the new baseline for a fresh decision, without writing.
    pub fn apply_studio(
        &mut self,
        document: &Value,
        baseline: &mut StudioSnapshot,
        clear_overrides: bool,
    ) -> Result<(), String> {
        use crate::reading_theme::CUSTOM_ID;
        let verified = Self::validate_studio(document)?;
        self.update(|_, current| {
            let latest = StudioSnapshot::from_values(current);
            if latest != *baseline {
                *baseline = latest;
                // i18n: Settings, Theme Studio, warning when a different window saved a new version during editing
                return Err(crate::tr!("The saved theme or its overrides changed. Apply again to replace the new version."));
            }
            if latest.has_overrides() && !clear_overrides {
                // i18n: Settings, Theme Studio, confirmation needed when replacing a customized theme
                return Err(crate::tr!("Confirm clearing the custom theme’s colour and font overrides to apply this draft."));
            }
            if clear_overrides {
                for key in OVERRIDE_KEYS {
                    if let Some(all) = current.get_mut(key).and_then(Value::as_object_mut)
                        && all.remove(CUSTOM_ID).is_some() && all.is_empty()
                    {
                        current.remove(key);
                    }
                }
            }
            current.insert(prefs::THEME_KEY.into(), Value::from(CUSTOM_ID));
            Ok(Some(verified))
        })
    }

    pub fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.save(key, Some(value.into()));
    }

    pub fn remove(&mut self, key: &str) {
        self.save(key, None);
    }

    /// Ordinary preferences still work for this session on write failure.
    /// Studio and imports require all-or-nothing publication and use update.
    fn save(&mut self, key: &str, value: Option<Value>) {
        if self.path.is_some() {
            let result = self.update(|previous, current| {
                if OVERRIDE_KEYS.contains(&key)
                    && current.get(key) != previous.get(key)
                {
                    merge_overrides(current, key, previous.get(key), value.as_ref());
                } else {
                    replace(current, key, value.clone());
                }
                Ok(None)
            });
            match result {
                Ok(()) => return,
                Err(error) => eprintln!("settings: {error}"),
            }
        }
        replace(&mut self.values, key, value);
        self.revision = self.revision.wrapping_add(1);
        if key == reading_theme::CUSTOM_KEY {
            let _ = reading_theme::restore(self.get(key));
        }
    }

    /// Edit the latest snapshot under the same lock as ordinary writers.
    /// Neither the local snapshot nor the UI slot changes before rename.
    pub(crate) fn update(
        &mut self,
        edit: impl FnOnce(&Map<String, Value>, &mut Map<String, Value>) -> Result<Option<Verified>, String>,
    ) -> Result<(), String> {
        let stage = |next: &mut Map<String, Value>| -> Result<Option<Verified>, String> {
            let studio = edit(&self.values, next)?;
            if let Some(verified) = &studio {
                next.insert(reading_theme::CUSTOM_KEY.into(), Value::Object(verified.spec.clone()));
            }
            Ok(studio)
        };
        let Some(path) = self.path() else {
            let mut next = self.values.clone();
            let studio = stage(&mut next)?;
            self.adopt(next, studio);
            return Ok(());
        };
        let failure = |e: std::io::Error| format!("cannot save {}: {e}", path.display());
        let _lock = lock_settings(path).map_err(failure)?;
        let mut next = Self::read(path)?;
        let foreign = [
            reading_theme::CUSTOM_KEY, prefs::THEME_KEY, prefs::COLOR_OVERRIDES_KEY,
            prefs::FONT_OVERRIDES_KEY, prefs::INTERACTION_MODE_KEY, prefs::VIM_KEY,
        ].into_iter().filter(|key| self.get(key) != next.get(*key)).collect::<Vec<_>>();
        let studio = stage(&mut next)?;
        write_settings(path, &next).map_err(failure)?;
        self.pending_theme.extend(foreign.into_iter().map(str::to_owned));
        self.adopt(next, studio);
        Ok(())
    }
}

fn replace(values: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        values.insert(key.to_owned(), value);
    } else {
        values.remove(key);
    }
}

/// The picker edits a snapshot of the whole map. Replay only its changed
/// fields so a stale window cannot resurrect cleared custom overrides or
/// erase another theme's edits, even when resetting the last local field.
fn merge_overrides(current: &mut Map<String, Value>, key: &str, before: Option<&Value>, after: Option<&Value>) {
    let empty = Map::new();
    let before = before.and_then(Value::as_object).unwrap_or(&empty);
    let after = after.and_then(Value::as_object).unwrap_or(&empty);
    let mut merged = current.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
    for theme in before.keys().chain(after.keys().filter(|id| !before.contains_key(*id))) {
        if before.get(theme) == after.get(theme) {
            continue;
        }
        let old = before.get(theme).and_then(Value::as_object).unwrap_or(&empty);
        let new = after.get(theme).and_then(Value::as_object).unwrap_or(&empty);
        let mut fields = merged.get(theme).and_then(Value::as_object).cloned().unwrap_or_default();
        for field in old.keys().filter(|f| !new.contains_key(*f)) {
            fields.remove(field);
        }
        for (field, value) in new {
            if old.get(field) != Some(value) {
                fields.insert(field.clone(), value.clone());
            }
        }
        replace(&mut merged, theme, (!fields.is_empty()).then_some(Value::Object(fields)));
    }
    replace(current, key, (!merged.is_empty()).then_some(Value::Object(merged)));
}

fn lock_settings(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let lock = open_private_file(Path::new(&name), false)?;
    lock.lock()?;
    Ok(lock)
}

fn write_settings(path: &Path, values: &Map<String, Value>) -> std::io::Result<()> {
    use std::io::Write;
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".tmp.{}", std::process::id()));
    let temp = Path::new(&name);
    let mut file = std::io::BufWriter::new(open_private_file(temp, true)?);
    let result = (|| {
        serde_json::to_writer_pretty(&mut file, values).map_err(std::io::Error::other)?;
        file.write_all(b"\n")?;
        file.flush()?;
        drop(file);
        std::fs::rename(temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result
}

fn open_private_file(path: &std::path::Path, truncate: bool) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(truncate);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

pub fn config_home() -> Option<PathBuf> {
    crate::dirs::config_home()
}

/// The default local Rust Host URL.
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:7690";

/// Trim and drop trailing slashes; empty means the local default Host.
pub fn normalized_base_url(value: &str) -> String {
    let trimmed = value.trim().trim_end_matches('/');
    if trimmed.is_empty() { DEFAULT_BASE_URL.into() } else { trimmed.to_owned() }
}

/// The Host token from `~/.config/clarp-host/config.toml` (falling back to
/// `~/.config/clarp/config.toml`), `auth_token = "..."`, used when the Host
/// runs on this machine.
pub fn token_from_config(contents: &str) -> String {
    static TOKEN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"(?m)^\s*auth_token\s*=\s*"([^"]*)""#).expect("pattern"));
    TOKEN
        .captures(contents)
        .ok()
        .flatten()
        .and_then(|caps| caps.get(1).map(|m| m.as_str().to_owned()))
        .unwrap_or_default()
}

/// Whether `base_url` names this machine (`localhost` or a loopback address).
pub fn is_loopback_url(base_url: &str) -> bool {
    let Ok(url) = url::Url::parse(base_url) else { return false };
    match url.host() {
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.');
            name.eq_ignore_ascii_case("localhost") || name.to_ascii_lowercase().ends_with(".localhost")
        }
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Reads the local Host admin token from `config_home/clarp-host/config.toml`,
/// falling back to the legacy `config_home/clarp/config.toml` when only the
/// legacy config file exists.
pub fn default_token_in(config_home: &std::path::Path) -> String {
    let primary = config_home.join("clarp-host").join("config.toml");
    if primary.is_file() {
        return std::fs::read_to_string(&primary)
            .ok()
            .map(|contents| token_from_config(&contents))
            .unwrap_or_default();
    }
    std::fs::read_to_string(config_home.join("clarp").join("config.toml"))
        .ok()
        .map(|contents| token_from_config(&contents))
        .unwrap_or_default()
}

/// The administrator token in config.toml belongs to the Host on this
/// machine. Sending it to a remote Host would leak it and would hide that
/// Host's own paired device credential, so only loopback URLs get it
/// (C++ `defaultToken(baseUrl)`).
pub fn default_token(base_url: &str) -> String {
    if !is_loopback_url(base_url) {
        return String::new();
    }
    config_home()
        .map(|config| default_token_in(&config))
        .unwrap_or_default()
}

/// The settings group for one chat's composer on one Host (C++
/// `draftScopeSettingsKey`): the SHA-256 of `base\0session`, so drafts never
/// leak between Hosts or conversations.
pub fn draft_scope_key(base_url: &str, session: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(normalized_base_url(base_url).as_bytes());
    hasher.update([0u8]);
    hasher.update(session.as_bytes());
    let digest: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("composerDrafts/{digest}")
}

/// Per-Host flag: this machine shares the Host's filesystem (C++
/// `sharedFilesystemSettingsKey`).
pub fn shared_filesystem_key(base_url: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest: String = Sha256::digest(normalized_base_url(base_url).as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    format!("connections/{digest}/sharedFilesystem")
}

/// Where the last revision read in a pair room is kept, per Host.
pub fn agent_conversation_seen_key(base_url: &str, conversation_id: &str) -> String {
    use sha2::{Digest, Sha256};
    let short = |text: &str| Sha256::digest(text.as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect::<String>();
    format!("agentConversations/{}/{}/seenRevision", short(base_url), short(conversation_id))
}
