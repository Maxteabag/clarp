# Top-25+ STT Auto-Detection Engine and OpenAI-Compatible Speech Adapter

Clarp's speech-to-text auto-detection engine inspects what transcription software, local model caches,
Host-managed models, API credentials, and OS-native speech frameworks are already available on the
Host machine, then deterministically selects the `#1` recommended ready-to-use provider without
leaking any secrets.

## Layer Boundaries

The feature follows Clarp's pure-domain / transport / host-edge split:

1. **`clarp-heard` (pure, zero-Host, zero-Tokio)**
   - `catalog.rs`: Static curated registry `TOP_25_STT_SERVICES` (31 entries: 17 local/OS engines
     and dictation apps + 14 cloud STT APIs) and lookup helpers (`find_service`,
     `services_by_category`, `openai_compatible_services`).
   - `discovery.rs`: Pure deterministic ranking function
     `rank_discovered_providers(&[ProbeSignal]) -> DiscoveryReport`.
2. **`clarp-speech` (speech adapter port)**
   - `openai_compat.rs`: Generic `OpenAiCompatibleListener` implementing `listen::Listener` over
     any OpenAI `/v1/audio/transcriptions` multipart endpoint, with preset constructors:
     - `OpenAiCompatibleListener::openai()` (`gpt-4o-transcribe`, `OPENAI_API_KEY`)
     - `OpenAiCompatibleListener::groq()` (`whisper-large-v3-turbo`, `GROQ_API_KEY`)
     - `OpenAiCompatibleListener::fireworks()` (`whisper-v3-turbo`, `FIREWORKS_API_KEY`)
     - `OpenAiCompatibleListener::mistral_voxtral()` (`voxtral-mini-latest`, `MISTRAL_API_KEY`)
     - `OpenAiCompatibleListener::local_openai_compat(base_url, model)` (Speaches, `whisper.cpp`
       server, LocalAI — optional auth header)
3. **`clarp-host::heard` (thin OS probe & HTTP edge)**
   - `discover.rs`: Read-only `ProbeContext` inspecting Host-managed models, `OwnerFile` TOML keys,
     environment variables, `PATH` executables, macOS `.app` bundles, local model caches, and OS
     platform capabilities inside `tokio::task::spawn_blocking`.
   - `routes/mod.rs`: Serves `GET /transcription/discover` returning `Json<DiscoveryReport>`.

## Deterministic Recommendation Hierarchy

`rank_discovered_providers` maps observed `ProbeSignal`s into five ordered `ReadinessTier` buckets
and sorts providers by `(Reverse(score), service_id)` so results are strictly deterministic and
independent of probe signal order or duplicate signals:

| Priority | `ReadinessTier` | Base Score | What Qualifies |
|---|---|---|---|
| 1 | `local_ready` | 4000+ | Clarp managed local model / own worker, configured local STT server endpoint, local model weight directory on disk, local CLI binary on `PATH`, installed desktop dictation app, or local STT config |
| 2 | `cloud_configured` | 3000+ | Cloud API key present in `OwnerFile` or environment, or readable cloud credentials file (e.g., Google ADC, AWS credentials) |
| 3 | `os_native_fallback` | 2000+ | Built-in OS speech framework available (e.g., Apple SpeechAnalyzer on macOS) |
| 4 | `one_click_local_install` | 1000+ | Local engine supported by Clarp's 1-click installer (`faster-whisper`, `cohere-transcribe`) |
| 5 | `available_to_configure` | 0+ | Known catalog service not yet installed or configured |

Within `local_ready`, ready-to-run local engines (managed models, local servers, binary + model
cache) outrank passive standalone dictation app bundles. Within `cloud_configured`, engines that
Clarp can invoke directly (`clarp_native` and `open_ai_compatible`) receive a protocol bonus over
unwired provider-specific REST APIs.

## Secret Safety & Latency Guarantees

- **Zero secret leakage by type:** `ProbeSignal` contains only `service_id`, `kind`, `present: bool`,
  and a structural `source_hint` (such as `"env:OPENAI_API_KEY"` or
  `"owner_config:[elevenlabs].api_key"`). Secret strings are never stored in `ProbeSignal` or
  `DiscoveryReport`.
- **Read-only, zero-network, <50ms probe:** `probe_machine` performs only metadata/stat calls,
  single-entry `read_dir` checks on known model cache directories, `PATH` executable bit checks,
  in-memory `OwnerFile` lookups, and env presence checks. It spawns zero subprocesses and opens zero
  network sockets (avoiding false positives from unrelated local dev servers on ports `:8000` or
  `:8080`).
- **Async runtime hygiene:** `GET /transcription/discover` offloads all filesystem and `PATH`
  probes to `tokio::task::spawn_blocking`.

## Curated Registry Coverage (`TOP_25_STT_SERVICES`)

- **Local Inference Engines (8):** `faster-whisper`, `cohere-transcribe`, `speaches`,
  `whisper-cpp`, `localai`, `mlx-whisper`, `sherpa-onnx`, `hyprwhspr`
- **Local Dictation Apps & Model Caches (8):** `superwhisper`, `macwhisper`, `voiceink`,
  `whispering`, `handy`, `spokenly`, `wispr-flow`, `aqua-voice`
- **OS-Native Speech Framework (1):** `apple-speech-analyzer`
- **Cloud STT APIs (14):** `elevenlabs`, `deepgram`, `openai`, `groq`, `cartesia`, `google-chirp`,
  `fireworks`, `mistral-voxtral`, `assemblyai`, `soniox`, `gladia`, `speechmatics`, `azure-speech`,
  `aws-transcribe`

## `GET /transcription/discover` Response Shape

```json
{
  "catalog_size": 31,
  "detected_count": 2,
  "ready_count": 2,
  "recommended": {
    "id": "whisper-cpp",
    "name": "whisper.cpp",
    "category": "local_engine",
    "protocol": "open_ai_compatible",
    "tier": "local_ready",
    "default_model": "ggml-large-v3-turbo",
    "clarp_engine_id": "whisper-cpp:ggml-large-v3-turbo",
    "score": 4472,
    "reason": "Local speech models detected on disk",
    "source_hints": ["models:~/.cache/whisper", "path:whisper-cli"]
  },
  "providers": [ ... ]
}
```

## `OpenAiCompatibleListener` Contract

- Sends `POST <endpoint>` with `multipart/form-data` containing `model`, `response_format`
  (default `"json"`), optional single `language` (multi-language sets like `"en,nb"` are omitted so
  the engine auto-detects), optional `prompt` (comma-joined vocabulary terms bounded to 800 chars),
  and `file` with MIME-mapped filename.
- Tracks `listen::Observation` (`note_handed` + `send_http`) so pre-send failures (missing key,
  DNS failure, connection refused) leave `observed.sent() == false`.
- Parses both compact `json` (`{"text": "..."}`) and `verbose_json` (`segments` with
  `no_speech_prob` and `duration`).
- Never includes bearer tokens or audio bytes in error strings.
