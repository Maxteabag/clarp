//! Curated Top-25+ speech-to-text services registry covering local macOS/Linux/cross-platform
//! dictation apps, local inference engines & model caches, OS-native speech frameworks, and
//! major cloud STT APIs.
//!
//! Pure static metadata with zero I/O or runtime dependencies so discovery, ranking, and UI
//! projections can be tested and reused anywhere.

use serde::{Deserialize, Serialize};

/// High-level deployment category for a transcription service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceCategory {
    /// Local STT inference engine or loopback server (whisper.cpp, faster-whisper, Speaches, etc.).
    LocalEngine,
    /// Desktop dictation application with local install or reusable model cache.
    LocalDictationApp,
    /// Hosted cloud transcription API.
    CloudApi,
    /// Built-in operating system speech recognition framework.
    OsNative,
}

/// How Clarp communicates with or reuses a transcription service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationProtocol {
    /// Native adapter built directly into `clarp-speech` / `clarp-host`.
    ClarpNative,
    /// Standard OpenAI `/v1/audio/transcriptions` multipart HTTP endpoint.
    OpenAiCompatible,
    /// Local CLI executable or reusable model weight directory.
    LocalCliOrModelReuse,
    /// Provider-specific REST or WebSocket API.
    ProviderRestApi,
    /// Native OS speech framework.
    OsNativeFramework,
}

/// Operating system availability of a transcription service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    CrossPlatform,
    MacOs,
    Linux,
}

/// Static specification of one curated speech-to-text service in [`TOP_25_STT_SERVICES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SttServiceSpec {
    /// Stable lowercase slug identifier.
    pub id: &'static str,
    /// Human-readable display name.
    pub name: &'static str,
    pub category: ServiceCategory,
    pub protocol: IntegrationProtocol,
    pub platform: Platform,
    /// Recommended default model identifier for this service.
    pub default_model: &'static str,
    /// Additional commonly used model identifiers.
    pub alternate_models: &'static [&'static str],
    /// Clarp Host engine identifier when directly selectable (`provider:model`), if any.
    pub clarp_engine_id: Option<&'static str>,
    /// Default HTTP transcription endpoint, when applicable.
    pub default_endpoint: Option<&'static str>,
    /// Environment variable names checked for boolean presence (values are never returned).
    pub env_vars: &'static [&'static str],
    /// Optional `[section]` in Clarp's owner TOML config.
    pub owner_config_section: Option<&'static str>,
    /// Optional key within `owner_config_section`.
    pub owner_config_key: Option<&'static str>,
    /// Executable names probed on `PATH`.
    pub cli_binaries: &'static [&'static str],
    /// macOS `.app` bundle paths checked on disk.
    pub app_bundles: &'static [&'static str],
    /// Model cache directories (`~/` expands to the user's home directory).
    pub model_paths: &'static [&'static str],
    /// Config, app-data, or credential paths (`~/` expands to the user's home directory).
    pub config_paths: &'static [&'static str],
    /// Whether audio remains local to the user's machine.
    pub privacy_local: bool,
    /// Whether Clarp Host can install this engine locally in one click.
    pub one_click_installable: bool,
    /// Deterministic tie-break priority within the same readiness tier (higher wins).
    pub tie_break_priority: u16,
}

const BASE_SPEC: SttServiceSpec = SttServiceSpec {
    id: "",
    name: "",
    category: ServiceCategory::CloudApi,
    protocol: IntegrationProtocol::ProviderRestApi,
    platform: Platform::CrossPlatform,
    default_model: "",
    alternate_models: &[],
    clarp_engine_id: None,
    default_endpoint: None,
    env_vars: &[],
    owner_config_section: None,
    owner_config_key: None,
    cli_binaries: &[],
    app_bundles: &[],
    model_paths: &[],
    config_paths: &[],
    privacy_local: false,
    one_click_installable: false,
    tie_break_priority: 50,
};

/// Curated Top-25+ transcription services registry covering 17 local/OS engines & dictation apps
/// and 14 major cloud STT APIs (31 total entries).
pub const TOP_25_STT_SERVICES: &[SttServiceSpec] = &[
    // --- Local inference engines & managed workers ---
    SttServiceSpec {
        id: "faster-whisper",
        name: "faster-whisper",
        category: ServiceCategory::LocalEngine,
        protocol: IntegrationProtocol::ClarpNative,
        default_model: "small.en",
        alternate_models: &["large-v3-turbo", "distil-large-v3"],
        clarp_engine_id: Some("faster-whisper:small.en"),
        cli_binaries: &["faster-whisper"],
        model_paths: &["~/.cache/huggingface/hub/models--Systran--faster-whisper-small.en"],
        privacy_local: true,
        one_click_installable: true,
        tie_break_priority: 98,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "cohere-transcribe",
        name: "Cohere Transcribe 2",
        category: ServiceCategory::LocalEngine,
        protocol: IntegrationProtocol::ClarpNative,
        default_model: "2b",
        clarp_engine_id: Some("cohere-transcribe:2b"),
        model_paths: &["~/.cache/clarp/models/cohere-transcribe"],
        privacy_local: true,
        one_click_installable: true,
        tie_break_priority: 96,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "speaches",
        name: "Speaches",
        category: ServiceCategory::LocalEngine,
        protocol: IntegrationProtocol::OpenAiCompatible,
        default_model: "Systran/faster-whisper-small",
        alternate_models: &["Systran/faster-whisper-large-v3"],
        clarp_engine_id: Some("speaches:Systran/faster-whisper-small"),
        default_endpoint: Some("http://127.0.0.1:8000/v1/audio/transcriptions"),
        env_vars: &["SPEACHES_BASE_URL"],
        owner_config_section: Some("speaches"),
        owner_config_key: Some("base_url"),
        cli_binaries: &["speaches"],
        model_paths: &["~/.cache/speaches"],
        config_paths: &["~/.config/speaches"],
        privacy_local: true,
        tie_break_priority: 94,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "whisper-cpp",
        name: "whisper.cpp",
        category: ServiceCategory::LocalEngine,
        protocol: IntegrationProtocol::OpenAiCompatible,
        default_model: "ggml-large-v3-turbo",
        alternate_models: &["ggml-base.en", "ggml-small.en"],
        clarp_engine_id: Some("whisper-cpp:ggml-large-v3-turbo"),
        default_endpoint: Some("http://127.0.0.1:8080/v1/audio/transcriptions"),
        env_vars: &["WHISPER_SERVER_URL"],
        owner_config_section: Some("whisper_cpp"),
        owner_config_key: Some("base_url"),
        cli_binaries: &["whisper-cli", "whisper-server"],
        model_paths: &["~/.cache/whisper", "~/.local/share/whisper.cpp/models"],
        privacy_local: true,
        tie_break_priority: 92,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "localai",
        name: "LocalAI",
        category: ServiceCategory::LocalEngine,
        protocol: IntegrationProtocol::OpenAiCompatible,
        default_model: "whisper-1",
        clarp_engine_id: Some("localai:whisper-1"),
        default_endpoint: Some("http://127.0.0.1:8080/v1/audio/transcriptions"),
        env_vars: &["LOCALAI_BASE_URL"],
        owner_config_section: Some("localai"),
        owner_config_key: Some("base_url"),
        cli_binaries: &["local-ai"],
        model_paths: &["~/.local/share/local-ai/models"],
        config_paths: &["~/.config/local-ai"],
        privacy_local: true,
        tie_break_priority: 90,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "mlx-whisper",
        name: "mlx-whisper",
        category: ServiceCategory::LocalEngine,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        platform: Platform::MacOs,
        default_model: "mlx-community/whisper-large-v3-turbo",
        alternate_models: &["mlx-community/whisper-small-mlx"],
        cli_binaries: &["mlx_whisper"],
        model_paths: &["~/.cache/mlx-whisper"],
        privacy_local: true,
        tie_break_priority: 88,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "sherpa-onnx",
        name: "Sherpa-ONNX / Parakeet",
        category: ServiceCategory::LocalEngine,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        default_model: "parakeet-tdt-0.6b-v2",
        alternate_models: &["sherpa-onnx-whisper-turbo"],
        env_vars: &["SHERPA_ONNX_MODEL_DIR"],
        cli_binaries: &["sherpa-onnx", "sherpa-onnx-offline"],
        model_paths: &["~/.cache/sherpa-onnx", "~/.local/share/sherpa-onnx"],
        privacy_local: true,
        tie_break_priority: 86,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "hyprwhspr",
        name: "hyprwhspr",
        category: ServiceCategory::LocalEngine,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        platform: Platform::Linux,
        default_model: "whisper-small",
        alternate_models: &["parakeet-tdt-0.6b-v2"],
        cli_binaries: &["hyprwhspr"],
        model_paths: &["~/.local/share/hyprwhspr/models"],
        config_paths: &["~/.config/hyprwhspr"],
        privacy_local: true,
        tie_break_priority: 84,
        ..BASE_SPEC
    },
    // --- Local dictation apps & model caches ---
    SttServiceSpec {
        id: "superwhisper",
        name: "Superwhisper",
        category: ServiceCategory::LocalDictationApp,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        platform: Platform::MacOs,
        default_model: "superwhisper-local",
        alternate_models: &["ultra-v3-turbo"],
        cli_binaries: &["superwhisper"],
        app_bundles: &["/Applications/Superwhisper.app"],
        model_paths: &["~/Documents/superwhisper/models"],
        config_paths: &["~/Documents/superwhisper/settings"],
        privacy_local: true,
        tie_break_priority: 80,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "macwhisper",
        name: "MacWhisper",
        category: ServiceCategory::LocalDictationApp,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        platform: Platform::MacOs,
        default_model: "macwhisper-local",
        alternate_models: &["ggml-large-v3-turbo"],
        app_bundles: &["/Applications/MacWhisper.app"],
        model_paths: &["~/Library/Application Support/MacWhisper/models"],
        config_paths: &["~/Library/Application Support/MacWhisper"],
        privacy_local: true,
        tie_break_priority: 78,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "voiceink",
        name: "VoiceInk",
        category: ServiceCategory::LocalDictationApp,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        platform: Platform::MacOs,
        default_model: "voiceink-local",
        alternate_models: &["ggml-large-v3-turbo"],
        app_bundles: &["/Applications/VoiceInk.app"],
        model_paths: &["~/Library/Application Support/com.prakashjoshipax.VoiceInk/models"],
        config_paths: &["~/Library/Application Support/com.prakashjoshipax.VoiceInk"],
        privacy_local: true,
        tie_break_priority: 76,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "whispering",
        name: "Whispering",
        category: ServiceCategory::LocalDictationApp,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        default_model: "whispering-local",
        cli_binaries: &["whispering"],
        app_bundles: &["/Applications/Whispering.app"],
        model_paths: &["~/.local/share/whispering/models"],
        config_paths: &["~/.config/whispering"],
        privacy_local: true,
        tie_break_priority: 74,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "handy",
        name: "Handy",
        category: ServiceCategory::LocalDictationApp,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        default_model: "handy-local",
        alternate_models: &["parakeet-v3"],
        cli_binaries: &["handy"],
        app_bundles: &["/Applications/Handy.app"],
        model_paths: &[
            "~/.local/share/com.pais.handy/models",
            "~/Library/Application Support/com.pais.handy/models",
        ],
        config_paths: &[
            "~/.config/com.pais.handy",
            "~/Library/Application Support/com.pais.handy",
        ],
        privacy_local: true,
        tie_break_priority: 72,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "spokenly",
        name: "Spokenly",
        category: ServiceCategory::LocalDictationApp,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        platform: Platform::MacOs,
        default_model: "spokenly-local",
        app_bundles: &["/Applications/Spokenly.app"],
        model_paths: &["~/Library/Application Support/Spokenly/models"],
        config_paths: &["~/Library/Application Support/Spokenly"],
        privacy_local: true,
        tie_break_priority: 70,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "wispr-flow",
        name: "Wispr Flow",
        category: ServiceCategory::LocalDictationApp,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        platform: Platform::MacOs,
        default_model: "wispr-flow",
        app_bundles: &["/Applications/Wispr Flow.app"],
        config_paths: &["~/Library/Application Support/Wispr Flow"],
        tie_break_priority: 68,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "aqua-voice",
        name: "Aqua Voice",
        category: ServiceCategory::LocalDictationApp,
        protocol: IntegrationProtocol::LocalCliOrModelReuse,
        platform: Platform::MacOs,
        default_model: "aqua-voice",
        app_bundles: &["/Applications/Aqua Voice.app"],
        config_paths: &["~/Library/Application Support/Aqua Voice"],
        tie_break_priority: 66,
        ..BASE_SPEC
    },
    // --- OS-native speech framework ---
    SttServiceSpec {
        id: "apple-speech-analyzer",
        name: "Apple SpeechAnalyzer",
        category: ServiceCategory::OsNative,
        protocol: IntegrationProtocol::OsNativeFramework,
        platform: Platform::MacOs,
        default_model: "apple-speech-analyzer",
        privacy_local: true,
        tie_break_priority: 60,
        ..BASE_SPEC
    },
    // --- Top Cloud STT APIs ---
    SttServiceSpec {
        id: "elevenlabs",
        name: "ElevenLabs Scribe v2",
        protocol: IntegrationProtocol::ClarpNative,
        default_model: "scribe_v2",
        clarp_engine_id: Some("elevenlabs:scribe_v2"),
        default_endpoint: Some("https://api.elevenlabs.io/v1/speech-to-text"),
        env_vars: &["ELEVEN_API_KEY", "ELEVENLABS_API_KEY"],
        owner_config_section: Some("elevenlabs"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 95,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "deepgram",
        name: "Deepgram Nova-3",
        protocol: IntegrationProtocol::ClarpNative,
        default_model: "nova-3",
        alternate_models: &["nova-3-general", "flux-general-en"],
        clarp_engine_id: Some("deepgram:nova-3"),
        default_endpoint: Some("https://api.deepgram.com/v1/listen"),
        env_vars: &["DEEPGRAM_API_KEY"],
        owner_config_section: Some("deepgram"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 93,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "openai",
        name: "OpenAI",
        protocol: IntegrationProtocol::OpenAiCompatible,
        default_model: "gpt-4o-transcribe",
        alternate_models: &["whisper-1"],
        clarp_engine_id: Some("openai:gpt-4o-transcribe"),
        default_endpoint: Some("https://api.openai.com/v1/audio/transcriptions"),
        env_vars: &["OPENAI_API_KEY"],
        owner_config_section: Some("openai"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 91,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "groq",
        name: "Groq",
        protocol: IntegrationProtocol::OpenAiCompatible,
        default_model: "whisper-large-v3-turbo",
        alternate_models: &["whisper-large-v3"],
        clarp_engine_id: Some("groq:whisper-large-v3-turbo"),
        default_endpoint: Some("https://api.groq.com/openai/v1/audio/transcriptions"),
        env_vars: &["GROQ_API_KEY"],
        owner_config_section: Some("groq"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 89,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "cartesia",
        name: "Cartesia Ink",
        protocol: IntegrationProtocol::ClarpNative,
        default_model: "ink-whisper",
        alternate_models: &["ink-2"],
        clarp_engine_id: Some("cartesia:ink-whisper"),
        default_endpoint: Some("https://api.cartesia.ai/stt"),
        env_vars: &["CARTESIA_API_KEY"],
        owner_config_section: Some("cartesia"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 87,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "google-gemini-transcribe",
        name: "Google Gemini Transcribe 1",
        protocol: IntegrationProtocol::ClarpNative,
        default_model: "gemini-transcribe-1",
        alternate_models: &["gemini-transcribe-1-smart", "gemini-transcribe-live-1"],
        clarp_engine_id: Some("google:gemini-transcribe-1"),
        default_endpoint: Some(
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-transcribe-1:generateContent",
        ),
        env_vars: &["GEMINI_API_KEY"],
        owner_config_section: Some("gemini"),
        owner_config_key: Some("api_key"),
        config_paths: &["~/.config/gemini-api/config.yaml"],
        tie_break_priority: 96,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "google-chirp",
        name: "Google Chirp 3",
        protocol: IntegrationProtocol::ClarpNative,
        default_model: "chirp_3",
        clarp_engine_id: Some("google:chirp_3"),
        default_endpoint: Some("https://eu-speech.googleapis.com/v2"),
        env_vars: &["GOOGLE_APPLICATION_CREDENTIALS"],
        owner_config_section: Some("google_stt"),
        owner_config_key: Some("project"),
        config_paths: &["~/.config/gcloud/application_default_credentials.json"],
        tie_break_priority: 85,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "fireworks",
        name: "Fireworks Whisper",
        protocol: IntegrationProtocol::OpenAiCompatible,
        default_model: "whisper-v3-turbo",
        alternate_models: &["whisper-v3"],
        clarp_engine_id: Some("fireworks:whisper-v3-turbo"),
        default_endpoint: Some(
            "https://audio-turbo.us-virginia-1.direct.fireworks.ai/v1/audio/transcriptions",
        ),
        env_vars: &["FIREWORKS_API_KEY"],
        owner_config_section: Some("fireworks"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 83,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "mistral-voxtral",
        name: "Mistral Voxtral",
        protocol: IntegrationProtocol::OpenAiCompatible,
        default_model: "voxtral-mini-latest",
        alternate_models: &["voxtral-small-latest"],
        clarp_engine_id: Some("mistral:voxtral-mini-latest"),
        default_endpoint: Some("https://api.mistral.ai/v1/audio/transcriptions"),
        env_vars: &["MISTRAL_API_KEY"],
        owner_config_section: Some("mistral"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 81,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "assemblyai",
        name: "AssemblyAI",
        default_model: "universal-2",
        alternate_models: &["slam-1"],
        default_endpoint: Some("https://api.assemblyai.com/v2/transcript"),
        env_vars: &["ASSEMBLYAI_API_KEY"],
        owner_config_section: Some("assemblyai"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 75,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "soniox",
        name: "Soniox",
        default_model: "stt-async-preview",
        alternate_models: &["stt-rt-preview"],
        default_endpoint: Some("https://api.soniox.com/v1/transcriptions"),
        env_vars: &["SONIOX_API_KEY"],
        owner_config_section: Some("soniox"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 73,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "gladia",
        name: "Gladia",
        default_model: "solaria-1",
        default_endpoint: Some("https://api.gladia.io/v2/pre-recorded"),
        env_vars: &["GLADIA_API_KEY"],
        owner_config_section: Some("gladia"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 71,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "speechmatics",
        name: "Speechmatics",
        default_model: "enhanced",
        alternate_models: &["standard"],
        default_endpoint: Some("https://asr.api.speechmatics.com/v2/jobs"),
        env_vars: &["SPEECHMATICS_API_KEY"],
        owner_config_section: Some("speechmatics"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 69,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "azure-speech",
        name: "Azure Speech",
        default_model: "azure-speech",
        alternate_models: &["fast-transcription"],
        env_vars: &["AZURE_SPEECH_KEY", "SPEECH_KEY"],
        owner_config_section: Some("azure_speech"),
        owner_config_key: Some("api_key"),
        tie_break_priority: 67,
        ..BASE_SPEC
    },
    SttServiceSpec {
        id: "aws-transcribe",
        name: "AWS Transcribe",
        default_model: "aws-transcribe",
        env_vars: &["AWS_ACCESS_KEY_ID", "AWS_PROFILE"],
        owner_config_section: Some("aws_transcribe"),
        owner_config_key: Some("profile"),
        config_paths: &["~/.aws/credentials"],
        tie_break_priority: 65,
        ..BASE_SPEC
    },
];

/// Finds a curated STT service by its stable slug identifier.
pub fn find_service(id: &str) -> Option<&'static SttServiceSpec> {
    TOP_25_STT_SERVICES.iter().find(|spec| spec.id == id)
}

/// Iterates over services belonging to a given [`ServiceCategory`].
pub fn services_by_category(
    category: ServiceCategory,
) -> impl Iterator<Item = &'static SttServiceSpec> {
    TOP_25_STT_SERVICES
        .iter()
        .filter(move |spec| spec.category == category)
}

/// Iterates over services speaking the OpenAI `/v1/audio/transcriptions` multipart protocol.
pub fn openai_compatible_services() -> impl Iterator<Item = &'static SttServiceSpec> {
    TOP_25_STT_SERVICES
        .iter()
        .filter(|spec| spec.protocol == IntegrationProtocol::OpenAiCompatible)
}
