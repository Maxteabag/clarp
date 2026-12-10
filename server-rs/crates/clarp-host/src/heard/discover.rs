//! Thin read-only OS, PATH, filesystem, and owner-config probe backing `GET /transcription/discover`.
//!
//! Performs zero writes, zero subprocess spawns, and zero external network calls. Every probe
//! runs inside `tokio::task::spawn_blocking` and produces non-secret [`ProbeSignal`]s for
//! [`clarp_heard::rank_discovered_providers`].

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use clarp_heard::{
    DiscoveryReport, ProbeSignal, ServiceCategory, SignalKind, SttServiceSpec,
    TOP_25_STT_SERVICES, rank_discovered_providers,
};
use toml::Table;

use crate::edge::App;
use crate::owner;

/// Closure used to look up environment variables during a machine probe.
pub(crate) type EnvLookup = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Inputs for a read-only machine probe. Separated from live process globals so unit tests can
/// exercise every platform, filesystem, PATH, env, and owner-config branch deterministically.
pub(crate) struct ProbeContext {
    pub home_dir: Option<PathBuf>,
    pub path_dirs: Vec<PathBuf>,
    /// Root prefix for absolute `.app` bundle paths (`/` in production, temp dir in tests).
    pub apps_root: PathBuf,
    pub is_macos: bool,
    pub has_own_worker: bool,
    pub managed_models: Vec<String>,
    pub owner_table: Option<Arc<Table>>,
    pub env_lookup: EnvLookup,
}

impl ProbeContext {
    /// Captures cheap Host metadata and process environment snapshot for a blocking probe.
    pub(crate) fn from_app(app: &App) -> Self {
        let managed_models = app
            .ears
            .inventory
            .models()
            .into_iter()
            .filter_map(|row| row["id"].as_str().map(str::to_owned))
            .collect();
        let path_dirs = std::env::var_os("PATH")
            .map(|raw| std::env::split_paths(&raw).collect())
            .unwrap_or_default();
        Self {
            home_dir: std::env::var_os("HOME").map(PathBuf::from),
            path_dirs,
            apps_root: PathBuf::from("/"),
            is_macos: cfg!(target_os = "macos"),
            has_own_worker: app.ears.own.is_some(),
            managed_models,
            owner_table: app.ears.keys.read_shared(),
            env_lookup: Box::new(|name| std::env::var(name).ok()),
        }
    }

    fn expand_home(&self, raw: &str) -> Option<PathBuf> {
        if let Some(rest) = raw.strip_prefix("~/") {
            self.home_dir.as_ref().map(|home| home.join(rest))
        } else {
            Some(PathBuf::from(raw))
        }
    }

    fn has_non_empty_env(&self, name: &str) -> bool {
        (self.env_lookup)(name).is_some_and(|val| !val.trim().is_empty())
    }
}

/// Runs the read-only STT discovery probe for `app` on a blocking thread.
pub(crate) async fn discover_for_app(app: &App) -> DiscoveryReport {
    let ctx = ProbeContext::from_app(app);
    tokio::task::spawn_blocking(move || discover_from_context(&ctx))
        .await
        .unwrap_or_else(|_| rank_discovered_providers(&[]))
}

/// `GET /transcription/discover`: probes local STT installations, model caches, Host managed
/// models, owner config keys, environment keys, and OS-native capabilities without leaking any
/// secret values, then returns the deterministically ranked [`DiscoveryReport`].
pub(super) async fn discover_route(State(app): State<App>) -> Json<DiscoveryReport> {
    Json(discover_for_app(&app).await)
}

/// Runs the full read-only probe against `ctx` and ranks all curated Top-25+ STT services.
pub(crate) fn discover_from_context(ctx: &ProbeContext) -> DiscoveryReport {
    let signals = probe_machine(ctx);
    rank_discovered_providers(&signals)
}

/// Collects non-secret [`ProbeSignal`]s for every entry in [`TOP_25_STT_SERVICES`].
pub(crate) fn probe_machine(ctx: &ProbeContext) -> Vec<ProbeSignal> {
    let mut signals = Vec::new();
    probe_host_managed(ctx, &mut signals);
    for spec in TOP_25_STT_SERVICES {
        probe_service(ctx, spec, &mut signals);
    }
    signals
}

fn probe_host_managed(ctx: &ProbeContext, out: &mut Vec<ProbeSignal>) {
    if ctx.has_own_worker {
        out.push(ProbeSignal::present(
            "faster-whisper",
            SignalKind::ManagedLocalModel,
            "host:own_worker",
        ));
    }
    for model_id in &ctx.managed_models {
        if model_id.starts_with("faster-whisper:") {
            out.push(ProbeSignal::present(
                "faster-whisper",
                SignalKind::ManagedLocalModel,
                "host:managed_inventory",
            ));
        } else if model_id.starts_with("cohere-transcribe:") {
            out.push(ProbeSignal::present(
                "cohere-transcribe",
                SignalKind::ManagedLocalModel,
                "host:managed_inventory",
            ));
        }
    }
}

fn probe_service(ctx: &ProbeContext, spec: &SttServiceSpec, out: &mut Vec<ProbeSignal>) {
    if spec.category == ServiceCategory::OsNative
        && spec.id == "apple-speech-analyzer"
        && ctx.is_macos
    {
        out.push(ProbeSignal::present(
            spec.id,
            SignalKind::OsNativeAvailable,
            "os:macos_speech_analyzer",
        ));
        return;
    }

    probe_owner_config(ctx, spec, out);
    probe_env_vars(ctx, spec, out);
    probe_binaries(ctx, spec, out);
    probe_app_bundles(ctx, spec, out);
    probe_model_paths(ctx, spec, out);
    probe_config_paths(ctx, spec, out);
}

fn probe_owner_config(ctx: &ProbeContext, spec: &SttServiceSpec, out: &mut Vec<ProbeSignal>) {
    let Some(table) = ctx.owner_table.as_deref() else {
        return;
    };
    if spec.id == "google-chirp" {
        if owner::google_speech(table).is_some() {
            out.push(ProbeSignal::present(
                spec.id,
                SignalKind::CloudCredentialsFilePresent,
                "owner_config:google_stt",
            ));
        }
        return;
    }
    if spec.id == "google-gemini-transcribe" {
        if owner::text_at(table, &["gemini", "api_key"]).is_some() {
            out.push(ProbeSignal::present(
                spec.id,
                SignalKind::CloudApiKeyPresent,
                "owner_config:[gemini].api_key",
            ));
        } else if owner::text_at(table, &["gemini_tts", "api_key"]).is_some() {
            out.push(ProbeSignal::present(
                spec.id,
                SignalKind::CloudApiKeyPresent,
                "owner_config:[gemini_tts].api_key",
            ));
        }
        return;
    }
    let (Some(section), Some(key)) = (spec.owner_config_section, spec.owner_config_key) else {
        return;
    };
    if owner::text_at(table, &[section, key]).is_some() {
        let kind = match spec.category {
            ServiceCategory::CloudApi => SignalKind::CloudApiKeyPresent,
            ServiceCategory::LocalEngine => SignalKind::LocalServerRunning,
            ServiceCategory::LocalDictationApp | ServiceCategory::OsNative => {
                SignalKind::LocalConfigPresent
            }
        };
        out.push(ProbeSignal::present(
            spec.id,
            kind,
            format!("owner_config:[{section}].{key}"),
        ));
    }
}

fn probe_env_vars(ctx: &ProbeContext, spec: &SttServiceSpec, out: &mut Vec<ProbeSignal>) {
    for &var in spec.env_vars {
        if var == "GOOGLE_APPLICATION_CREDENTIALS" {
            if let Some(raw_path) = (ctx.env_lookup)(var)
                && let Some(path) = ctx.expand_home(raw_path.trim())
                && path.is_file()
            {
                out.push(ProbeSignal::present(
                    spec.id,
                    SignalKind::CloudCredentialsFilePresent,
                    format!("env:{var}"),
                ));
            }
            continue;
        }
        if !ctx.has_non_empty_env(var) {
            continue;
        }
        let kind = match spec.category {
            ServiceCategory::CloudApi => SignalKind::CloudApiKeyPresent,
            ServiceCategory::LocalEngine if var.ends_with("_URL") => SignalKind::LocalServerRunning,
            ServiceCategory::LocalEngine if var.ends_with("_DIR") => SignalKind::LocalModelCache,
            ServiceCategory::LocalEngine
            | ServiceCategory::LocalDictationApp
            | ServiceCategory::OsNative => SignalKind::LocalConfigPresent,
        };
        out.push(ProbeSignal::present(spec.id, kind, format!("env:{var}")));
    }
}

fn probe_binaries(ctx: &ProbeContext, spec: &SttServiceSpec, out: &mut Vec<ProbeSignal>) {
    for &binary in spec.cli_binaries {
        if ctx
            .path_dirs
            .iter()
            .any(|dir| is_executable(&dir.join(binary)))
        {
            out.push(ProbeSignal::present(
                spec.id,
                SignalKind::LocalBinaryInstalled,
                format!("path:{binary}"),
            ));
        }
    }
}

fn probe_app_bundles(ctx: &ProbeContext, spec: &SttServiceSpec, out: &mut Vec<ProbeSignal>) {
    if !ctx.is_macos {
        return;
    }
    for &bundle in spec.app_bundles {
        let stripped = bundle.trim_start_matches('/');
        let system_path = ctx.apps_root.join(stripped);
        let user_path = ctx
            .home_dir
            .as_ref()
            .map(|home| home.join(stripped));
        if system_path.exists() || user_path.is_some_and(|p| p.exists()) {
            out.push(ProbeSignal::present(
                spec.id,
                SignalKind::DesktopAppInstalled,
                format!("app:{bundle}"),
            ));
        }
    }
}

fn probe_model_paths(ctx: &ProbeContext, spec: &SttServiceSpec, out: &mut Vec<ProbeSignal>) {
    for &raw_path in spec.model_paths {
        let Some(path) = ctx.expand_home(raw_path) else {
            continue;
        };
        if path.is_file() || dir_has_entries(&path) {
            out.push(ProbeSignal::present(
                spec.id,
                SignalKind::LocalModelCache,
                format!("models:{raw_path}"),
            ));
        }
    }
}

fn probe_config_paths(ctx: &ProbeContext, spec: &SttServiceSpec, out: &mut Vec<ProbeSignal>) {
    for &raw_path in spec.config_paths {
        if spec.id == "google-gemini-transcribe"
            && raw_path == "~/.config/gemini-api/config.yaml"
        {
            if ctx
                .home_dir
                .as_deref()
                .and_then(owner::gemini_api_config_key)
                .is_some()
            {
                out.push(ProbeSignal::present(
                    spec.id,
                    SignalKind::CloudApiKeyPresent,
                    format!("config:{raw_path}"),
                ));
            }
            continue;
        }
        let Some(path) = ctx.expand_home(raw_path) else {
            continue;
        };
        if !path.exists() {
            continue;
        }
        let kind = match spec.category {
            ServiceCategory::CloudApi => SignalKind::CloudCredentialsFilePresent,
            ServiceCategory::LocalDictationApp => SignalKind::DesktopAppInstalled,
            ServiceCategory::LocalEngine | ServiceCategory::OsNative => {
                SignalKind::LocalConfigPresent
            }
        };
        let prefix = match spec.category {
            ServiceCategory::LocalDictationApp => "app_data",
            _ => "config",
        };
        out.push(ProbeSignal::present(
            spec.id,
            kind,
            format!("{prefix}:{raw_path}"),
        ));
    }
}

fn dir_has_entries(path: &Path) -> bool {
    std::fs::read_dir(path)
        .ok()
        .and_then(|mut entries| entries.next())
        .is_some()
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "discover_tests.rs"]
mod tests;
