//! Pure deterministic ranking of discovered transcription providers from machine probe signals.
//!
//! By design, [`ProbeSignal`] carries only boolean presence and a non-secret `source_hint`
//! (such as `"env:OPENAI_API_KEY"` or `"models:~/Documents/superwhisper/models"`). No API keys,
//! tokens, or file contents ever enter this module or appear in [`DiscoveryReport`].

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::catalog::{
    IntegrationProtocol, Platform, ServiceCategory, SttServiceSpec, TOP_25_STT_SERVICES,
};

/// Kind of read-only machine evidence observed for a transcription service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalKind {
    /// Clarp Host's own local worker or managed local model is installed and ready.
    ManagedLocalModel,
    /// A local loopback STT server or endpoint configuration is present.
    LocalServerRunning,
    /// Local speech model weights were found on disk.
    LocalModelCache,
    /// A local STT executable was found on `PATH`.
    LocalBinaryInstalled,
    /// A desktop dictation app bundle or app data folder was found.
    DesktopAppInstalled,
    /// A local STT service configuration directory was found.
    LocalConfigPresent,
    /// A cloud API key is present in Clarp config or process environment (value never read/leaked).
    CloudApiKeyPresent,
    /// A cloud service-account or credentials file is readable on disk.
    CloudCredentialsFilePresent,
    /// An OS-native speech recognition framework is available on this platform.
    OsNativeAvailable,
}

/// One non-secret probe observation for a service in [`TOP_25_STT_SERVICES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeSignal {
    /// Service slug matching [`SttServiceSpec::id`].
    pub service_id: String,
    /// Category of evidence observed.
    pub kind: SignalKind,
    /// Boolean presence flag. Only `true` signals contribute positive readiness evidence.
    pub present: bool,
    /// Safe non-secret hint describing where the signal came from (e.g. `"env:GROQ_API_KEY"`).
    pub source_hint: String,
}

impl ProbeSignal {
    /// Constructs a positive (`present = true`) probe signal.
    pub fn present(
        service_id: impl Into<String>,
        kind: SignalKind,
        source_hint: impl Into<String>,
    ) -> Self {
        Self {
            service_id: service_id.into(),
            kind,
            present: true,
            source_hint: source_hint.into(),
        }
    }

    /// Constructs a negative (`present = false`) probe signal.
    pub fn absent(
        service_id: impl Into<String>,
        kind: SignalKind,
        source_hint: impl Into<String>,
    ) -> Self {
        Self {
            service_id: service_id.into(),
            kind,
            present: false,
            source_hint: source_hint.into(),
        }
    }
}

/// Ordered readiness tiers matching Clarp's auto-detection recommendation policy:
/// 1. Already-installed local models / servers / dictation apps
/// 2. Already-configured cloud API keys / credentials
/// 3. OS-native speech framework fallback
/// 4. 1-click local model installation
/// 5. Unconfigured catalog entries
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadinessTier {
    LocalReady,
    CloudConfigured,
    OsNativeFallback,
    OneClickLocalInstall,
    AvailableToConfigure,
}

impl ReadinessTier {
    /// Whether the provider can be used right now without installing a model or adding a key.
    pub fn is_ready_now(self) -> bool {
        matches!(
            self,
            Self::LocalReady | Self::CloudConfigured | Self::OsNativeFallback
        )
    }

    /// Whether this tier is eligible to be chosen as the #1 recommended provider.
    fn is_recommendable(self) -> bool {
        !matches!(self, Self::AvailableToConfigure)
    }
}

/// Ranked view of one service from [`TOP_25_STT_SERVICES`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredProvider {
    pub id: String,
    pub name: String,
    pub category: ServiceCategory,
    pub protocol: IntegrationProtocol,
    pub platform: Platform,
    pub default_model: String,
    pub alternate_models: Vec<String>,
    pub clarp_engine_id: Option<String>,
    pub default_endpoint: Option<String>,
    pub privacy_local: bool,
    pub one_click_installable: bool,
    pub detected: bool,
    pub ready: bool,
    pub recommended: bool,
    pub tier: ReadinessTier,
    pub score: u32,
    pub reason: String,
    pub signal_kinds: Vec<SignalKind>,
    pub source_hints: Vec<String>,
}

/// Summary of the #1 recommended transcription provider selected by [`rank_discovered_providers`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecommendedProvider {
    pub id: String,
    pub name: String,
    pub category: ServiceCategory,
    pub protocol: IntegrationProtocol,
    pub tier: ReadinessTier,
    pub default_model: String,
    pub clarp_engine_id: Option<String>,
    pub score: u32,
    pub reason: String,
    pub source_hints: Vec<String>,
}

/// Complete deterministic output of machine STT discovery and provider ranking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryReport {
    pub catalog_size: usize,
    pub detected_count: usize,
    pub ready_count: usize,
    pub recommended: Option<RecommendedProvider>,
    pub providers: Vec<DiscoveredProvider>,
}

const TIER_LOCAL_READY_BASE: u32 = 4000;
const TIER_CLOUD_CONFIGURED_BASE: u32 = 3000;
const TIER_OS_NATIVE_BASE: u32 = 2000;
const TIER_ONE_CLICK_LOCAL_BASE: u32 = 1000;

/// Ranks all services in [`TOP_25_STT_SERVICES`] deterministically from raw [`ProbeSignal`]s
/// and selects the #1 recommended provider.
///
/// Priority order:
/// 1. Already-installed local models, servers, binaries, or dictation apps (`LocalReady`)
/// 2. Already-configured cloud API keys or credential files (`CloudConfigured`)
/// 3. OS-native speech recognition fallback (`OsNativeFallback`)
/// 4. 1-click local installable engines (`OneClickLocalInstall`)
/// 5. Remaining unconfigured services (`AvailableToConfigure`)
pub fn rank_discovered_providers(signals: &[ProbeSignal]) -> DiscoveryReport {
    let mut observed: BTreeMap<&str, (BTreeSet<SignalKind>, BTreeSet<String>)> = BTreeMap::new();
    for signal in signals {
        if !signal.present {
            continue;
        }
        let entry = observed.entry(signal.service_id.as_str()).or_default();
        entry.0.insert(signal.kind);
        let hint = signal.source_hint.trim();
        if !hint.is_empty() {
            entry.1.insert(hint.to_string());
        }
    }

    let mut providers: Vec<DiscoveredProvider> = TOP_25_STT_SERVICES
        .iter()
        .map(|spec| {
            let (kinds, hints) = observed
                .get(spec.id)
                .map(|(k, h)| (k.clone(), h.clone()))
                .unwrap_or_default();
            evaluate_service(spec, kinds, hints)
        })
        .collect();

    providers.sort_by(|a, b| Reverse(a.score).cmp(&Reverse(b.score)).then_with(|| a.id.cmp(&b.id)));

    let mut recommended = None;
    if let Some(top) = providers.iter_mut().find(|p| p.tier.is_recommendable()) {
        top.recommended = true;
        recommended = Some(RecommendedProvider {
            id: top.id.clone(),
            name: top.name.clone(),
            category: top.category,
            protocol: top.protocol,
            tier: top.tier,
            default_model: top.default_model.clone(),
            clarp_engine_id: top.clarp_engine_id.clone(),
            score: top.score,
            reason: top.reason.clone(),
            source_hints: top.source_hints.clone(),
        });
    }

    let detected_count = providers.iter().filter(|p| p.detected).count();
    let ready_count = providers.iter().filter(|p| p.ready).count();

    DiscoveryReport {
        catalog_size: TOP_25_STT_SERVICES.len(),
        detected_count,
        ready_count,
        recommended,
        providers,
    }
}

fn evaluate_service(
    spec: &SttServiceSpec,
    kinds: BTreeSet<SignalKind>,
    hints: BTreeSet<String>,
) -> DiscoveredProvider {
    let detected = !kinds.is_empty();
    let (tier, score, reason) = score_service(spec, &kinds);
    let ready = tier.is_ready_now();
    DiscoveredProvider {
        id: spec.id.to_string(),
        name: spec.name.to_string(),
        category: spec.category,
        protocol: spec.protocol,
        platform: spec.platform,
        default_model: spec.default_model.to_string(),
        alternate_models: spec
            .alternate_models
            .iter()
            .map(|m| (*m).to_string())
            .collect(),
        clarp_engine_id: spec.clarp_engine_id.map(str::to_string),
        default_endpoint: spec.default_endpoint.map(str::to_string),
        privacy_local: spec.privacy_local,
        one_click_installable: spec.one_click_installable,
        detected,
        ready,
        recommended: false,
        tier,
        score,
        reason: reason.to_string(),
        signal_kinds: kinds.into_iter().collect(),
        source_hints: hints.into_iter().collect(),
    }
}

fn score_service(
    spec: &SttServiceSpec,
    kinds: &BTreeSet<SignalKind>,
) -> (ReadinessTier, u32, &'static str) {
    let tie = u32::from(spec.tie_break_priority);
    let protocol_bonus = match spec.protocol {
        IntegrationProtocol::ClarpNative => 120,
        IntegrationProtocol::OpenAiCompatible => 100,
        IntegrationProtocol::OsNativeFramework => 60,
        IntegrationProtocol::LocalCliOrModelReuse => 40,
        IntegrationProtocol::ProviderRestApi => 0,
    };

    if has_local_readiness(kinds) {
        let local_bonus = if kinds.contains(&SignalKind::ManagedLocalModel) {
            340
        } else if kinds.contains(&SignalKind::LocalServerRunning) {
            320
        } else if kinds.contains(&SignalKind::LocalModelCache)
            && kinds.contains(&SignalKind::LocalBinaryInstalled)
        {
            280
        } else if kinds.contains(&SignalKind::LocalModelCache) {
            240
        } else if kinds.contains(&SignalKind::LocalBinaryInstalled) {
            200
        } else if kinds.contains(&SignalKind::DesktopAppInstalled) {
            140
        } else {
            100
        };
        let reason = if kinds.contains(&SignalKind::ManagedLocalModel) {
            "Managed local model already installed and ready"
        } else if kinds.contains(&SignalKind::LocalServerRunning) {
            "Local STT server endpoint configured and ready"
        } else if kinds.contains(&SignalKind::LocalModelCache) {
            "Local speech models detected on disk"
        } else if kinds.contains(&SignalKind::LocalBinaryInstalled) {
            "Local STT executable detected on PATH"
        } else if kinds.contains(&SignalKind::DesktopAppInstalled) {
            "Local dictation app detected on this machine"
        } else {
            "Local STT configuration detected on disk"
        };
        return (
            ReadinessTier::LocalReady,
            TIER_LOCAL_READY_BASE + local_bonus + protocol_bonus + tie,
            reason,
        );
    }

    if kinds.contains(&SignalKind::CloudApiKeyPresent)
        || kinds.contains(&SignalKind::CloudCredentialsFilePresent)
    {
        let key_bonus = if kinds.contains(&SignalKind::CloudApiKeyPresent) {
            40
        } else {
            20
        };
        let reason = if kinds.contains(&SignalKind::CloudApiKeyPresent) {
            "Cloud API key configured"
        } else {
            "Cloud credentials file configured"
        };
        return (
            ReadinessTier::CloudConfigured,
            TIER_CLOUD_CONFIGURED_BASE + key_bonus + protocol_bonus + tie,
            reason,
        );
    }

    if kinds.contains(&SignalKind::OsNativeAvailable) {
        return (
            ReadinessTier::OsNativeFallback,
            TIER_OS_NATIVE_BASE + protocol_bonus + tie,
            "Built-in OS speech recognition available",
        );
    }

    if spec.one_click_installable {
        return (
            ReadinessTier::OneClickLocalInstall,
            TIER_ONE_CLICK_LOCAL_BASE + protocol_bonus + tie,
            "Available for 1-click local model installation",
        );
    }

    (
        ReadinessTier::AvailableToConfigure,
        tie,
        "Not yet installed or configured",
    )
}

fn has_local_readiness(kinds: &BTreeSet<SignalKind>) -> bool {
    kinds.iter().any(|kind| {
        matches!(
            kind,
            SignalKind::ManagedLocalModel
                | SignalKind::LocalServerRunning
                | SignalKind::LocalModelCache
                | SignalKind::LocalBinaryInstalled
                | SignalKind::DesktopAppInstalled
                | SignalKind::LocalConfigPresent
        )
    })
}
