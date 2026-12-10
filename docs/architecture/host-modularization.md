# Rust Host Modularization Architecture

**Status:** Canonical Host Reference  
**Scope:** `server-rs/` (43-crate Cargo workspace)  
**Related:** [`pod-feature-contract.md`](pod-feature-contract.md), [`state-and-boundaries.md`](state-and-boundaries.md), `server-rs/REBUILD.md`, `docs/compatibility.md`

---

## 1. Workspace Dependency Layers (43 Crates)

`server-rs/` is organized as a 43-crate Cargo workspace (Rust edition 2024) arranged in strict acyclic layers. Lower layers know nothing about HTTP, Tokio runtime orchestration, or optional product features; `clarp-feature-sdk` owns the pure feature descriptor, event-prefix policy, registry-spec resolution, and boundary audit contracts (depending only on `clarp-protocol` + `serde`); standalone domain crates (`clarp-schedules`, `clarp-skills`, `clarp-quota`, `clarp-privacy`, `clarp-push`, `clarp-hygiene`, `clarp-search`, `clarp-experience`, `clarp-transit`, `clarp-heard`, `clarp-connector`, and all Layer 3 feature crates) carry zero `clarp-host` or `axum` dependencies so feature changes compile and test in seconds; `clarp-host` is the single binary composition root and `clarp-shim` is the standalone per-turn process supervisor.

```mermaid
flowchart TD
    subgraph L0["Layer 0: Foundation, Wire Types & Feature SDK"]
        protocol["clarp-protocol"]
        feature_sdk["clarp-feature-sdk"]
        ports["clarp-ports"]
        child["clarp-child"]
        tool_args["clarp-tool-args"]
        acp["clarp-acp"]
        spool["clarp-spool"]
        hook["clarp-provider-hook"]
        schedules["clarp-schedules"]
        sealed["clarp-sealed (dev)"]
    end

    subgraph L1["Layer 1: Storage, Codec & Media Adapters"]
        codec["clarp-codec"]
        store_mem["clarp-store-mem"]
        store_sqlite["clarp-store-sqlite"]
        store_files["clarp-store-files"]
        speech["clarp-speech"]
    end

    subgraph L2["Layer 2: Pure Core & Execution"]
        kernel["clarp-kernel"]
        backend["clarp-backend"]
        actor["clarp-actor"]
    end

    subgraph L3["Layer 3: Standalone Domain Crates"]
        intentions["clarp-intentions"]
        dashboards["clarp-dashboards"]
        teams["clarp-teams"]
        stories["clarp-stories"]
        janitors["clarp-janitors"]
        oracle["clarp-oracle"]
        calls["clarp-calls"]
        meetings["clarp-meetings"]
        artifacts["clarp-artifacts"]
        voice["clarp-voice"]
        goals_domain["clarp-goals-domain"]
        org["clarp-org"]
        vocabulary["clarp-vocabulary"]
        skills["clarp-skills"]
        quota["clarp-quota"]
        privacy["clarp-privacy"]
        push["clarp-push"]
        hygiene["clarp-hygiene"]
        search["clarp-search"]
        experience["clarp-experience"]
        transit["clarp-transit"]
        heard["clarp-heard"]
        connector["clarp-connector"]
    end

    subgraph L4["Layer 4: Binaries & Composition Root"]
        host["clarp-host"]
        shim["clarp-shim"]
    end

    feature_sdk --> protocol
    codec --> ports
    store_mem --> ports
    store_sqlite --> ports
    store_files --> ports
    speech --> child

    kernel --> ports
    kernel --> child
    kernel --> tool_args
    kernel --> hook
    kernel --> speech
    kernel --> spool
    kernel --> schedules

    backend --> kernel
    backend --> child
    backend --> speech
    backend --> spool
    backend --> acp

    actor --> backend
    actor --> kernel
    actor --> ports
    actor --> spool

    teams --> kernel
    teams --> ports

    shim --> hook
    shim --> tool_args
    shim --> acp
    shim --> spool

    host --> protocol
    host --> feature_sdk
    host --> actor
    host --> backend
    host --> kernel
    host --> ports
    host --> codec
    host --> store_sqlite
    host --> store_files
    host --> store_mem
    host --> speech
    host --> spool
    host --> child
    host --> shim
    host --> intentions
    host --> dashboards
    host --> teams
    host --> stories
    host --> janitors
    host --> oracle
    host --> calls
    host --> meetings
    host --> artifacts
    host --> voice
    host --> goals_domain
    host --> org
    host --> vocabulary
    host --> schedules
    host --> skills
    host --> quota
    host --> privacy
    host --> push
    host --> hygiene
    host --> search
    host --> experience
    host --> transit
    host --> heard
    host --> connector
```

### Crate Inventory by Layer

| Layer | Crate | Path | Internal Dependencies | Responsibility |
| --- | --- | --- | --- | --- |
| 0 | `clarp-protocol` | `crates/clarp-protocol` | *(none)* | Typed client wire contract (`ServerInfo`, `Module`, `ModulePreset`/`Preset`, `ModulesManifest`, events, snapshots, requests/responses) shared with Rust clients |
| 0 | `clarp-feature-sdk` | `crates/clarp-feature-sdk` | `clarp-protocol` | Host-independent plug-and-play feature SDK: `FeatureDescriptor`, `FeatureManifestEntry`, `EventPrefixPolicy`/`EventKinds`, `RegistrySpec`, and `FeatureBoundaryAudit` (zero `clarp-host`, `axum`, or `tokio`) |
| 0 | `clarp-ports` | `crates/clarp-ports` | *(none)* | Storage, blob, key-value, codec, and clock traits plus port conformance suites |
| 0 | `clarp-child` | `crates/clarp-child` | *(none)* | Canonical child-process command builder and sanitized child environment |
| 0 | `clarp-tool-args` | `crates/clarp-tool-args` | *(none)* | Shared CLI flag and argument builders for managed agent tool processes |
| 0 | `clarp-acp` | `crates/clarp-acp` | *(none)* | Agent Client Protocol framing and message types |
| 0 | `clarp-spool` | `crates/clarp-spool` | *(none)* | Append-only turn output spool format written by `clarp-shim` and tailed by `clarp-actor` |
| 0 | `clarp-provider-hook` | `crates/clarp-kernel/provider-hook` | *(none)* | Provider pre-tool hook payload/binding protocol shared between kernel and shim |
| 0 | `clarp-schedules` | `crates/clarp-schedules` | *(none)* | Standalone recurring schedules domain: 5-field UTC cron & shortcut parser, next-run calculator, `Schedules` CRUD/due/run state machine, and HTTP request validation (zero `clarp-host`/`axum`/`tokio`) |
| 0 | `clarp-sealed` | `crates/clarp-sealed` | *(none)* | Test-only clean-environment process builder (`dev-dependency` of `clarp-host` and `clarp-shim`) |
| 1 | `clarp-codec` | `crates/clarp-codec` | `clarp-ports` | Body compression codecs (`none`, `zstd`, dictionary-backed `zstd`) |
| 1 | `clarp-store-mem` | `crates/clarp-store-mem` | `clarp-ports` | In-memory log, key-value, and blob engines for unit tests and the deterministic simulator |
| 1 | `clarp-store-sqlite` | `crates/clarp-store-sqlite` | `clarp-ports` | Production SQLite log (`agents/<id>/log.db`), fleet key-value (`fleet.db`), and FTS5 search index (`search.db`) |
| 1 | `clarp-store-files` | `crates/clarp-store-files` | `clarp-ports` | Content-addressed blob storage on disk (`media/<prefix>/<name>`) |
| 1 | `clarp-speech` | `crates/clarp-speech` | `clarp-child` | Audio/speech text normalization, listening utilities, and speech command helpers |
| 2 | `clarp-kernel` | `crates/clarp-kernel` | `clarp-child`, `clarp-tool-args`, `clarp-provider-hook`, `clarp-ports`, `clarp-schedules`, `clarp-speech`, `clarp-spool` | Pure, I/O-free state machines: turns, journal, live projection, account pools, goals, artifacts, calls, rings, router flow, janitors, notifications, privacy |
| 2 | `clarp-backend` | `crates/clarp-backend` | `clarp-child`, `clarp-kernel`, `clarp-speech`, `clarp-spool`, `clarp-acp` | Backend port and tool interpreters (Claude, Codex, Grok, Muse, OpenCode, scripted test backend) plus cross-backend transit |
| 2 | `clarp-actor` | `crates/clarp-actor` | `clarp-backend`, `clarp-kernel`, `clarp-ports`, `clarp-spool` | Single-agent actor loop (without OS threads): admission, spool pumping, paging, conversation splitting, restart rejoin |
| 3 | `clarp-intentions` | `crates/clarp-intentions` | *(none)* | Standalone intentions domain: text classification, status/progress rules, records, payloads, and store operations |
| 3 | `clarp-dashboards` | `crates/clarp-dashboards` | *(none)* | Standalone dashboards domain: models, schema validation, and storage rules |
| 3 | `clarp-teams` | `crates/clarp-teams` | `clarp-kernel`, `clarp-ports` | Standalone multi-agent teams desk, state machine, and `teams.db` persistence |
| 3 | `clarp-stories` | `crates/clarp-stories` | *(none)* | Standalone stories domain: CLI parsing, media/90s video-cap & split plans, slide/group builders, grouping/filtering/recap policies |
| 3 | `clarp-janitors` | `crates/clarp-janitors` | *(none)* | Standalone janitors domain: config/scope/revision rules, per-table book diffing, runner sleep-budget scheduling, run-state transitions, CLI payload builders |
| 3 | `clarp-oracle` | `crates/clarp-oracle` | *(none)* | Standalone oracle domain: primary/status config contracts, voice-provider picker projection & language normalization, context/roster privacy policies, session query contract, ElevenLabs Realtime state machine |
| 3 | `clarp-calls` | `crates/clarp-calls` | *(none)* | Standalone calls domain: call & ring authorization/request validation, ring availability/recents state machines, zero-alloc base64 PCM audio framing, live-tool delegation receipt policies, `clarp-admin call` CLI parsing |
| 3 | `clarp-meetings` | `crates/clarp-meetings` | *(none)* | Standalone meetings domain: group-call roster contact resolution, deterministic turn/floor control state machine, bounded meeting history & staleness expiry, meeting request validation & event prefixes |
| 3 | `clarp-artifacts` | `crates/clarp-artifacts` | *(none)* | Standalone artifacts domain: artifact/html-form/report/decision/render-spec models & field typing, HTTPS origin allowlist normalization, immutable report revision checks, list truncation/plan slimming serializers, `clarp-agent-artifacts` CLI parsing |
| 3 | `clarp-voice` | `crates/clarp-voice` | *(none)* | Standalone voice domain: built-in provider registry & key-name mapping, host catalogue/engine availability projection, voice profile & settings validation, preview/narration prompt & cache-key policies, herald prefixes & clip retention eviction rules |
| 3 | `clarp-goals-domain` | `crates/clarp-goals-domain` | *(none)* | Standalone goals domain: `clarp-goal` CLI parsing, plan/step/criterion/budget/checkpoint validation & state transitions, `/task-plan/*` & `/agent-goal*` request validation, keeper receipt retention & plan summary projections, Goals hub event constants |
| 3 | `clarp-org` | `crates/clarp-org` | *(none)* | Standalone organization policy & governance domain: signed bundle models, canonical JSON & Ed25519 signature verification, skill SHA-256 verification, `EffectivePolicy` tool/domain/STT enforcement, strict MCP config materialization, 3-layer Room prompt shield, egress DLP scrubber, human attribution |
| 3 | `clarp-vocabulary` | `crates/clarp-vocabulary` | *(none)* | Standalone vocabulary & transcription-judgment domain: provider resolution & circuit breaker, LLM chat request/response framing, `/judgments/settings` validation/status projection, diagnostic audio-clip framing & retention eviction, run audit indexing & git workspace parsers |
| 3 | `clarp-skills` | `crates/clarp-skills` | *(none)* | Standalone managed skills domain: manifest validation, `requires`/`requires_bin` binary-dependency gating, symlink state & stale-release link classification, reconciliation action planning, and status/toggle contracts (zero `clarp-host`/`axum`/`tokio`) |
| 3 | `clarp-quota` | `crates/clarp-quota` | *(none)* | Standalone quota domain: window normalization, seat/pool failover verdicts, reset-time/cooldown backoff (`ReadBackoff`), held limit release policies (`HeldLimits`), verification caching, rollout parsers, and pure wire types (zero `clarp-host`/`axum`/`tokio`) |
| 3 | `clarp-privacy` | `crates/clarp-privacy` | *(none)* | Standalone bound-privacy domain: reader access rules (`may_read`, `read_with`), fail-closed route classification table (`CLASSES`), JSON/SSE redaction engine (`Withheld`), owner-approval binding/reader cards, and pure wire types (zero `clarp-host`/`axum`/`tokio`) |
| 3 | `clarp-push` | `crates/clarp-push` | *(none)* | Standalone push domain: payload framing metadata (`FrameMeta`, priority/push-type), monotonic observation ordering (`Order`), read/ring deduplication (`Reads`, `RingAlerts`), badge-wake coalescing (`BadgeWakePolicy`), device token validation, and APNs delivery/backoff classification (zero `clarp-host`/`axum`/`tokio`) |
| 3 | `clarp-hygiene` | `crates/clarp-hygiene` | *(none)* | Standalone storage hygiene domain: retention constants, filename classifiers (`is_heard_temp`, `is_heard_clip`, `split_sub_agent_file`, `is_upload_staging_temp`), deterministic prune planners (`plan_heard_prune`, `plan_sub_agent_prune`, `plan_upload_staging_prune`), dormant-log classification/prioritization (`classify_dormant_log`, `plan_dormant_logs`), and serializable dry-run & sweep report types (zero `clarp-host`/`axum`/`tokio`) |
| 3 | `clarp-search` | `crates/clarp-search` | *(none)* | Standalone message search domain: HTTP query normalization & validation (`normalize_query`), FTS5 term escaping/tokenization (`fts_query`), cursor parsing, zero-alloc sentinel stripping & snippet part splitting, UTF-8 text capping, indexability/resting filters, hub signal classification, and search wire formatting (zero `clarp-host`/`axum`/`tokio`) |
| 3 | `clarp-experience` | `crates/clarp-experience` | *(none)* | Standalone experience-watch domain: threshold & recipient routing (`ExperienceSettings`), check classifiers (queue/wait/sends, open cards, MetricKit & crash signals, scroll-flash build gating, release-hold command classification, skill health), backend turn-failure windowing, findings-book open/1h-retold-dedup/clear lifecycle, and daily/CLI summary formatting (zero `clarp-host`/`axum`/`tokio`) |
| 3 | `clarp-transit` | `crates/clarp-transit` | *(none)* | Standalone agent backend transit domain: transit manifest/book (`TransitBook`, `TransitRecord`, idempotent request lookup, mailbox fencing, bounded eviction), carry-budget sizing & Codex context-window selection, UTF-8 summary truncation, target backend validation & availability judgment (`judge_provider_row`), and wire/copy builders (zero `clarp-host`/`axum`/`tokio`) |
| 3 | `clarp-heard` | `crates/clarp-heard` | *(none)* | Standalone heard/ambient speech domain: transcription settings validation & clamping, local-only cloud-speech filter & routing policies (`filter_local_only_order`), per-agent hearing patch/status views, utterance/content-length/timeline framing, kept-job fingerprint checks, and capabilities/providers/budgets wire builders (zero `clarp-host`/`axum`/`tokio`) |
| 3 | `clarp-connector` | `crates/clarp-connector` | *(none)* | Standalone relay connector domain: capability/route schemas, relay auth & duplicate Host-ID registration validation, consecutive rapid-flap damping & deterministic jittered redial delays, secret-free loss telemetry (`Lost`), WebSocket/Latin-1 header framing, and multi-identity `/network/relay` wire status builders (zero `clarp-host`/`axum`/`tokio`) |
| 4 | `clarp-shim` | `crates/clarp-shim` | `clarp-provider-hook`, `clarp-tool-args`, `clarp-acp`, `clarp-spool` | Detached per-turn and persistent-lane child supervisor (`clarp-shim`, `clarp-hook`) so Host restarts never interrupt running turns |
| 4 | `clarp-host` | `crates/clarp-host` | All runtime workspace crates above | Main `clarp-host` binary: HTTP/SSE/WS edge, auth & pairing, agent threads, lane management, fleet, hub, and the `PodHostFeature` composition root |

---

## 2. Optional Features: `PodHostFeature`, `HostFeatureRegistry`, `CATALOG`, and `SharedPart`

All optional product capabilities in `clarp-host` are composed through **Inversion of Control** in `crates/clarp-host/src/features/mod.rs`.

### Baseline vs. Optional Modules

The Host recognizes 19 canonical modules (`clarp_protocol::modules::Module::ALL`, re-exported from `clarp_host::modules`):

- **5 Baseline modules (`Module::STANDARD`):** `chats`, `core`, `settings` (always-on core) plus `updates` and `notifications`. These stay wired directly by the Host core and are tracked in `HostFeatureRegistry.baseline` when enabled.
- **14 Optional modules (`features::CATALOG`):** Every non-baseline module has exactly one `FeatureEntry` in `features::CATALOG`. There is zero legacy fallback.

### `PodHostFeature` Trait

Each optional module implements `PodHostFeature: Send + Sync`:

- **Identity & metadata:** `id()`, `is_core()`, `capabilities()` (entries in `edge::FEATURES` withheld from `GET /server-info` while disabled), and `event_kinds()` (`EventKinds` used by `hub` / `/events` filtering even when disabled).
- **Typed service export:** `service() -> Option<Arc<dyn Any + Send + Sync>>`, looked up by type through `HostFeatureRegistry::service::<T>()` (e.g. `clarp_teams::Desk`, `calls::opening_launch::Gate`).
- **HTTP mounting:** `routes() -> Router<App>`, merged into the Axum router inside all core auth/scope/privacy middleware. Disabled features mount zero routes and fall through to 404.
- **Lifecycle hooks (in boot order):**
  1. `FeatureEntry::build(&FeatureBuild)` — runs once at boot inside `HostFeatureRegistry::compose` **only if enabled**. Disabled features are never constructed and open no databases or channels.
  2. `at_start(&FeatureContext)` — preparation before the Host waits for all agent rows (e.g. installing built-in janitors).
  3. `recover(&FeatureContext)` — restart recovery after the Host passes the door (e.g. rebinding live calls); an error aborts boot.
  4. `start_workers(&FeatureContext)` — spawns background tasks/timers once agents are open.
- **Hub event dispatch:** `listens()` and `on_event(&HostEvent)`. A single hub dispatcher task is spawned only if at least one registered feature returns `listens() == true`.
- **CLI & tool dispatch:** `admin_command()` / `run_admin_command()` for `clarp-admin <command>` and `agent_tool()` / `run_agent_tool()` for dedicated agent tools (e.g. `clarp-story`).

### `SharedPart` (`GENERATION` and `SPEECH`)

Capabilities shared by multiple optional features live in `crates/clarp-host/src/features/speech.rs` behind the `SharedPart` trait (`key`, `prepare`, `at_door`, `start_workers`). The registry deduplicates all declared shared parts across enabled catalog entries in catalog order; if none of the owning features are enabled, the part never prepares, runs, or spawns workers.

| `SharedPart` | Key | Declared By | Lifecycle Actions |
| --- | --- | --- | --- |
| `speech::GENERATION` | `"listen-first-generation"` | `calls`, `voice` | `prepare`: bootstraps the listen-first generation directory (`calls::generation::bootstrap`) before stores open |
| `speech::SPEECH` | `"speech"` | `calls`, `meetings`, `voice` | `at_door`: loads voice names (`app.mouth.start_voice_names()`); `start_workers`: spawns hourly sweep of orphaned transcription model staging |

Before the registry is built, early boot code can query `features::wants_shared(&config, key)` without naming individual modules.

### `features::CATALOG` (All 14 Optional Modules)

| Module (`Module::*`) | Feature Module | Shared Parts | Routes | Lifecycle / Workers / Listeners | Commands, Tools & Services | Withheld `FEATURES` Capabilities |
| --- | --- | --- | --- | --- | --- | --- |
| `calls` | `features::calls` | `GENERATION`, `SPEECH` | *(core)* | `recover` (call bindings), `start_workers` (ring resume, 60s opening prune, opening launch) | Service: `calls::opening_launch::Gate` | *(none)* |
| `car_mode` | `features::events_only` | — | — | — | — | *(none)* |
| `dashboards` | `features::dashboards` | — | Yes | — | — | *(none)* |
| `flic` | `features::events_only` | — | — | — | — | *(none)* |
| `goals` | `features::goals` | — | *(core)* | `start_workers` | — | *(none)* |
| `intentions` | `features::intentions` | — | Yes | `start_workers`, `listens` + `on_event` | `clarp-admin intention` | *(none)* |
| `janitors` | `features::janitors` | — | Yes | `at_start` (install built-ins), `start_workers` | — | `janitor_scheduled_tasks`, `janitor_adaptive_intervals` |
| `meetings` | `features::meetings` | `SPEECH` | *(core)* | — | — | *(none)* |
| `oracle` | `features::oracle` | — | Yes | `start_workers` | — | `oracle`, `oracle_contact`, `oracle_direct_contact`, `oracle_context_memory`, `oracle_earcons`, `oracle_handoff`, `oracle_gemini_voice`, `oracle_internal_primary`, `oracle_eleven_realtime`, `oracle_eleven_norwegian_transcription` |
| `podcasts` | `features::events_only` | — | — | — | — | *(none)* |
| `stories` | `features::stories` | — | *(core)* | — | Agent tool: `clarp-story` | *(none)* |
| `teams` | `features::teams` | — | Yes | `start_workers` | `clarp-admin leader-decision`; Service: `clarp_teams::Desk` | `teams` |
| `voice` | `features::voice` | `GENERATION`, `SPEECH` | *(core)* | — | — | *(none)* |
| `watch` | `features::events_only` | — | — | — | — | *(none)* |

### `HostFeatureRegistry` Composition Flow

1. `HostFeatureRegistry::compose(&FeatureBuild { config, tables })` computes deduplicated `shared` parts from `CATALOG` and runs `part.prepare(build)` for each.
2. Iterates `Module::ALL`: enabled catalog entries are built via `(entry.build)(build)?`; disabled catalog entries contribute their `capabilities` to `withheld`; enabled `Module::STANDARD` entries are recorded in `baseline`.
3. `GET /server-info` (`edge/server_info.rs`) publishes `registry.modules_manifest()` (`clarp_protocol::modules::ModulesManifest`) as `modules` and filters `edge::FEATURES` through `registry.advertises(name)`.
4. `edge::router` merges `registry.routes()` without checking any module names.
5. `hub::event_module` delegates to `features::event_module`, which classifies hub events from `CATALOG` declarations regardless of whether the owning feature is active, so `/events` strips disabled feature traffic.

---

## 3. Automated Boundary & Lint Guards

Architectural boundaries in `server-rs/` are enforced by automated tests and workspace-level lints rather than convention alone:

| Guard | Location | What It Enforces |
| --- | --- | --- |
| `the_boot_and_the_router_never_check_a_module` | `crates/clarp-host/src/features/tests.rs` | Delegates to `clarp_feature_sdk::FeatureBoundaryAudit::audit_no_module_checks` over `src/main.rs`, `src/edge.rs`, and all files under `src/edge/**`; fails if any file calls `is_enabled(Module::...)` or `modules.is_enabled(...)`. Forces all optional gating through `HostFeatureRegistry`. |
| `no_workspace_source_file_exceeds_750_lines` | `crates/clarp-host/src/features/tests.rs` | Delegates to `clarp_feature_sdk::FeatureBoundaryAudit::audit_source_line_ceiling(crates_dir, 43, 750)` across **all 43 workspace crates** under `server-rs/crates/` (`*/src/**` including nested crates such as `clarp-kernel/provider-hook`, excluding `tests.rs`, `*_tests.rs`, and `tests/` subdirectories) and fails if any file exceeds **750 lines**. |
| `standalone_feature_crates_never_depend_on_host_or_axum` | `crates/clarp-host/src/features/tests.rs` | Parses `[dependencies]`, `[dev-dependencies]`, `[build-dependencies]`, and target dependency tables in `clarp-feature-sdk` and all 24 standalone feature/domain crates (`clarp-stories`, `clarp-janitors`, `clarp-oracle`, `clarp-calls`, `clarp-meetings`, `clarp-artifacts`, `clarp-voice`, `clarp-goals-domain`, `clarp-org`, `clarp-vocabulary`, `clarp-dashboards`, `clarp-intentions`, `clarp-teams`, `clarp-schedules`, `clarp-skills`, `clarp-quota`, `clarp-privacy`, `clarp-push`, `clarp-hygiene`, `clarp-search`, `clarp-experience`, `clarp-transit`, `clarp-heard`, `clarp-connector`) and forbids `clarp-host` or `axum` dependencies (plus forbids `tokio` in all 24 pure synchronous crates) via `FeatureBoundaryAudit::audit_crate_dependencies`. |
| `feature_catalog_full_parity_and_isolation` | `crates/clarp-host/src/features/tests.rs` | Verifies 1:1 parity between `clarp_protocol::modules::Module::OPTIONAL` and `CATALOG`/`CATALOG_DESCRIPTORS`, zero duplicate feature IDs or event prefixes/overlaps, and zero route-table panics when composing and mounting `all_enabled`, `minimal`, and every single-feature-enabled preset in isolation. |
| `every_catalog_entry_builds_the_feature_it_describes` | `crates/clarp-host/src/features/tests.rs` | Runs `clarp_feature_sdk::FeatureBoundaryAudit::audit_catalog(&CATALOG_DESCRIPTORS)` (1:1 `Module::OPTIONAL` coverage, disjoint event prefix policies, unique capability/command/tool ownership) and verifies every built feature matches its static `FeatureDescriptor` and shared part keys. |
| `child_commands` | `crates/clarp-host/tests/child_commands.rs` | Parses every production Rust source file in the workspace with `syn` (tracking `use ... as` and `type` aliases plus macro token trees) and forbids direct `Command::new` construction outside the explicit exempt files (`clarp-child`, `clarp-sealed`, `clarp-host/src/child.rs`, `clarp-shim`). All spawned processes inherit the sanitized Host child environment. |
| `unkept` | `crates/clarp-host/src/unkept.rs` | `no_write_of_the_host_has_its_failure_thrown_away` scans Host sources so no persistence write silently drops a `Result` (`let _ = ...`); paired `at_the_port` tests verify storage failures surface to callers or are coalesced cleanly to stderr without leaking values. |
| `test_rust_contract.py` | `server-rs/tools/tests/test_rust_contract.py` | Keeps `HOST_CONTRACT` and `FEATURES` in `crates/clarp-host/src/edge.rs` in lockstep with `docs/compatibility.md`: newest Rust row equals `HOST_CONTRACT`, rows are strictly descending and unique, no feature exceeds `HOST_CONTRACT`, and every Rust feature from contract 145 onward is named in its row. |
| Workspace lints | `server-rs/Cargo.toml` | `[workspace.lints.rust] unsafe_code = "forbid"` and `[workspace.lints.clippy] unwrap_used = "deny"`, `expect_used = "deny"` across all production code. |

---

## 4. Plug-and-Play Feature Template (`clarp-feature-sdk`, 3 Steps)

With `clarp-feature-sdk` owning `FeatureDescriptor`, `EventPrefixPolicy` (`EventKinds`), `RegistrySpec`, and `FeatureBoundaryAudit`, plugging in a new optional Host feature takes 3 steps:

1. **Declare the canonical module key and pure domain crate.**
   - Add the new variant to `Module` in `server-rs/crates/clarp-protocol/src/modules.rs` (key, aliases, `Module::ALL`, `Module::OPTIONAL`, and preset membership).
   - Place pure domain rules in a standalone Layer 3 crate (`server-rs/crates/clarp-<feature>/`) with zero `clarp-host`, `axum`, or `tokio` dependencies, and add it to `server-rs/tools/test-feature` and `STANDALONE_FEATURES` in `features/tests.rs`.

2. **Implement `PodHostFeature` and export its static `clarp-feature-sdk` contract constants.**
   Add `server-rs/crates/clarp-host/src/features/<feature>/mod.rs` exporting `CAPABILITIES`, `EVENT_KINDS: EventPrefixPolicy`, `build(&FeatureBuild<'_>)`, and a `PodHostFeature` struct implementing only the hooks it needs (`routes`, `service`, `at_start`, `recover`, `start_workers`, `listens`/`on_event`, `admin_command`, `agent_tool`). Keep every non-test file at or below the **750-LOC** workspace ceiling.

3. **Register one `FeatureEntry` (wrapping `FeatureDescriptor`) in `features::CATALOG` + ship contract/skills.**
   ```rust
   FeatureEntry {
       descriptor: FeatureDescriptor {
           module: Module::MyFeature,
           capabilities: my_feature::CAPABILITIES,
           event_kinds: &my_feature::EVENT_KINDS,
           shared_parts: &[],
           admin_command: None,
           agent_tool: None,
       },
       shared: &[],
       build: my_feature::build,
   }
   ```
   - `CATALOG_DESCRIPTORS` projects automatically at compile time; `RegistrySpec::resolve`, `event_module`, and `FeatureBoundaryAudit::audit_catalog` pick up the new entry with zero edits to `main.rs`, `edge.rs`, or `edge/**`.
   - If the feature adds client-visible routes or capabilities, bump `HOST_CONTRACT`, update `edge::FEATURES`, add the top row in `docs/compatibility.md` (checked by `test_rust_contract.py`), classify routes in `bound_privacy::CLASSES`, and ship matching agent skill docs under `skills/`.

---

## 5. Wave 10 Decomposition Summary (1,500-LOC Ceiling)

Wave 10 tightened the automated core-crate ceiling from **1,800 → 1,500 LOC** (`no_core_source_file_exceeds_1500_lines`) by decomposing all 12 remaining non-test files above 1,500 LOC across `clarp-host` and `clarp-kernel` with zero public or crate API breakage, and removing all remaining dead `#[allow(dead_code)]` wrappers in `clarp-host/src/`:

- `clarp-host/src/agent/mod.rs` (1,687 LOC) → `agent/mod.rs` + `agent/ask.rs`
- `clarp-host/src/agent/handle.rs` (1,514 LOC) → `agent/handle/{mod,log,services}.rs`
- `clarp-host/src/storage_hygiene.rs` (1,676 LOC) → `storage_hygiene/{mod,prune,dormant_logs,tests}.rs`
- `clarp-host/src/calls/live.rs` (1,649 LOC) → `calls/live/{mod,desk,session,tests}.rs`
- `clarp-host/src/search.rs` (1,620 LOC) → `search/{mod,indexer,query,tests}.rs`
- `clarp-host/src/hub.rs` (1,612 LOC) → `hub/{mod,reserved,tests}.rs` (plus removal of dead `activity_seq` / `last_activity_ms` atomics and `#[allow(dead_code)]` getters)
- `clarp-host/src/experience_watch/checks.rs` (1,554 LOC) → `experience_watch/checks/{mod,tests}.rs`
- `clarp-host/src/agent_transit.rs` (1,554 LOC) → `agent_transit/{mod,carry,runner,tests}.rs`
- `clarp-host/src/edge.rs` (1,514 LOC) → `edge.rs` (preserving `HOST_CONTRACT` and `FEATURES`) + `edge/{types,guards}.rs`
- `clarp-kernel/src/rings.rs` (1,676 LOC) → `rings/{mod,state,tests}.rs` (existing `binding.rs`, `live.rs`, `opening.rs` preserved)
- `clarp-kernel/src/artifacts.rs` (1,595 LOC) → `artifacts/{mod,validate,book,tests}.rs` (existing submodules preserved)
- `clarp-kernel/src/python/folds.rs` (1,537 LOC) → `python/folds/{mod,lower,upper}.rs` (with `server-rs/tools/casefold-table.py` updated to emit the split layout)
- Dead legacy cleanup: removed dead `#[allow(dead_code)]` `PREVIEW_FIELDS` constant in `edge/agents/mod.rs` and dead `Hub::activity_seq` / `Hub::last_activity_ms` getters/atomics in `hub/mod.rs` (0 remaining `#[allow(dead_code)]` attributes in `clarp-host/src/`).

---

## 6. Wave 11 Final Workspace Sweep (All 21 Crates <= 1,500 LOC)

Wave 11 decomposed the last 3 non-test source files exceeding 1,500 LOC anywhere in the 21-crate `server-rs/` workspace and widened the automated size guard from the 4 core crates to **all 21 crates** (`no_workspace_source_file_exceeds_1500_lines`):

- `clarp-shim/src/main.rs` (2,468 LOC) → `main.rs` + `cli.rs` + `io.rs` + `control.rs` + `main_tests.rs` (zero CLI/behavior changes)
- `clarp-shim/src/opencode_lane_runtime.rs` (1,593 LOC) → `opencode_lane_runtime/{mod,serve,steer,tests}.rs` (plus removal of its stale `Command::new` exemption in `clarp-host/tests/child_commands.rs`)
- `clarp-store-sqlite/src/lib.rs` (1,837 LOC) → `lib.rs` + `compaction.rs` + `kv.rs` + `tests.rs` (zero public API breakage; all crate-root items preserved via re-exports)
- Guard widened: `no_core_source_file_exceeds_1500_lines` → `no_workspace_source_file_exceeds_1500_lines` walking every crate `src/` directory under `server-rs/crates/` (all 21 crates, `<= 1,500 LOC`).

---

## 7. Fast Isolated Feature Test Workflow (43-Crate Workspace)

Because `clarp-feature-sdk` and all 24 standalone domain crates (`clarp-stories`, `clarp-janitors`, `clarp-oracle`, `clarp-calls`, `clarp-meetings`, `clarp-artifacts`, `clarp-voice`, `clarp-goals-domain`, `clarp-org`, `clarp-vocabulary`, `clarp-dashboards`, `clarp-intentions`, `clarp-teams`, `clarp-schedules`, `clarp-skills`, `clarp-quota`, `clarp-privacy`, `clarp-push`, `clarp-hygiene`, `clarp-search`, `clarp-experience`, `clarp-transit`, `clarp-heard`, `clarp-connector`) carry zero `clarp-host` or `axum` dependencies, SDK and domain edits can be tested in seconds without recompiling `clarp-host`:

```bash
# Test the feature SDK or one standalone feature domain crate
server-rs/tools/test-feature sdk
server-rs/tools/test-feature stories
server-rs/tools/test-feature janitors
server-rs/tools/test-feature oracle
server-rs/tools/test-feature calls
server-rs/tools/test-feature meetings
server-rs/tools/test-feature artifacts
server-rs/tools/test-feature voice
server-rs/tools/test-feature goals
server-rs/tools/test-feature org
server-rs/tools/test-feature vocabulary
server-rs/tools/test-feature schedules
server-rs/tools/test-feature skills
server-rs/tools/test-feature quota
server-rs/tools/test-feature privacy
server-rs/tools/test-feature push
server-rs/tools/test-feature hygiene
server-rs/tools/test-feature search
server-rs/tools/test-feature experience
server-rs/tools/test-feature transit
server-rs/tools/test-feature heard
server-rs/tools/test-feature connector

# Test the feature SDK + all 24 standalone feature domain crates in one pass (25 crates)
server-rs/tools/test-feature --all

# List supported standalone feature crates
server-rs/tools/test-feature --list
```

`server-rs/tools/test-feature` runs `cargo test --locked -p clarp-<feature>` through `buildbox-cargo` when available (falling back to local `cargo` in standalone contributor environments or when `CLARP_TEST_FEATURE_LOCAL=1` is set).

### Host Wave 1 Domain Extractions (21 → 24 Crates)

- **`clarp-stories`** (zero `clarp-host`/`axum`/`tokio`): extracted CLI parsing, media/90s video-cap and split-segment planning, slide/group artifact payload builders, delete validation, and story grouping/filtering/recap policies out of `clarp-host/src/features/stories/tool.rs`.
- **`clarp-janitors`** (zero `clarp-host`/`axum`/`tokio`): extracted per-table book diffing, scope/revision/config normalization, built-in janitor seeding rules, policy/frozen-model helpers, runner sleep-budget scheduling, turn-end run-state classification, and `clarp-admin janitor` CLI payload builders out of `clarp-host/src/janitors/` and `clarp-host/src/admin_tool/janitor.rs`.
- **`clarp-oracle`** (zero `clarp-host`/`axum`/`tokio`): extracted primary/status configuration contracts, voice-provider picker projection & transcription language normalization, ElevenLabs Realtime client-secret/URL builders and full deterministic session state machine, roster ranking/cloud-speech privacy redaction, call query contract validation, and handoff principal resolution out of `clarp-host/src/oracle.rs` and `clarp-host/src/oracle/`.
- **SOLID Isolation Guard:** added `standalone_feature_crates_never_depend_on_host_or_axum` in `crates/clarp-host/src/features/mod.rs` and tightened the workspace crate count check to `>= 24`.

### Host Wave 2 Domain Extractions & Hot-Path Performance (24 → 27 Crates)

- **`clarp-calls`** (zero `clarp-host`/`axum`/`tokio`): extracted call & ring principal authorization, start/change/live-call request validation, ring state machine/availability/recents/wait-tracker policies, zero-allocation base64 PCM audio validation & wire framing, live-tool delegation receipt & reconciliation policies, and `clarp-admin call` CLI argument validation out of `clarp-host/src/calls/` and `clarp-host/src/admin_tool/comms.rs`.
- **`clarp-meetings`** (zero `clarp-host`/`axum`/`tokio`): extracted group-call roster contact resolution, deterministic turn/floor control state machine (`Meeting`), bounded meeting history & staleness sweep (`PrincipalHistory`, `MeetingBook`), request validation, and event prefix classification wired into `clarp-host/src/features/meetings/mod.rs`.
- **`clarp-artifacts`** (zero `clarp-host`/`axum`/`tokio`): extracted artifact/html-form/report/decision/render-spec domain constants & field classifiers, exact HTTPS `connect_origins` allowlist normalization/validation, immutable report revision checks, list truncation/plan slimming/streaming serializers (`SlimPayload`, `PayloadWithContent`, `ContentOmitted`), and `clarp-agent-artifacts` CLI parsing out of `clarp-host/src/library/`, `clarp-host/src/render_spec.rs`, and `clarp-host/src/artifact_tool.rs`.
- **SOLID Isolation Guard & Runner:** expanded `standalone_feature_crates_never_depend_on_host_or_axum` to enforce all **9** standalone feature crates (8 zero-Tokio pure sync crates), tightened the workspace crate floor to `>= 27`, and added `calls`, `meetings`, and `artifacts` to `server-rs/tools/test-feature`.
- **Hot-Path SSE & Cache Performance (Zero Behavior Change):**
  - **Single-allocation SSE framing (`hub/mod.rs`, `carried.rs`):** `Hub::numbered`, `Published::from_value`, `Hub::show`, and `edge::events::rows_of` now serialize directly into one `Bytes` SSE frame and expose `json` / `whole` as a zero-copy `SharedStr` slice into the same allocation (cutting per-publish heap allocations from **3 → 1** and halving hub ring-buffer JSON memory).
  - **Pre-extracted `ring_id` & pre-framed `farewell_frame` (`hub/mod.rs`, `edge/events.rs`):** eliminates per-subscriber `serde_json::from_str` on `agent-ring` fan-out and per-subscriber SSE framing on graceful shutdown.
  - **Zero-allocation preview folding (`chat_previews.rs`, `edge/events.rs`):** `fate_meta_refs`, `Previews::full_refs`, and `Previews::changed_refs` avoid cloning `session`/`agent_id` `String`s on every streaming live delta and folded event per preview subscriber.
  - **Stack-buffer weak `ETag` header formatting (`tagged.rs`, `edge/caches/mod.rs`, `library/cache.rs`) & `wire/events.rs`:** eliminates per-hit `format!("W/\"{tag}\"")` heap allocations on cached snapshot/hot-route/library/304 responses and avoids cloning `trace_id` on `dispatched` events.

### Host Wave 3 Domain Extractions, 1,250-LOC Ceiling & Dep-Graph Hygiene (27 → 29 Crates)

- **`clarp-voice`** (zero `clarp-host`/`axum`/`tokio`): extracted built-in provider registry & key-name mapping, host catalogue/engine availability projection, Cartesia voice row/name projection, voice profile & settings validation (`POST /tts/providers`, `POST /agent-voice`), preview/narration prompt & cache-key/ETag/fallback policies, herald prefixes, voice hub event constants, and `<data>/audio` clip retention eviction rules out of `clarp-host/src/voice/{mod,catalog,profile,preview,herald,speak}.rs`, `voices.rs`, and `features/voice/mod.rs`.
- **`clarp-goals-domain`** (zero `clarp-host`/`axum`/`tokio`): extracted `clarp-goal` CLI argument parsing (`Ask`, `About`, `Written`, `owner_of`), plan/step/criterion status transitions, goal execution budgets, checkpoint & `/task-plan/*` + `/agent-goal*` validation, Goal keeper receipt ordering/age/global-cap pruning & summary projection, bookkeeping listener job/wake IDs, and Goals hub event constants out of `clarp-host/src/{goaltool,plans,keeper,goal_listener,native_goal_routes}.rs`, `agent/asks/goals.rs`, and `features/goals/mod.rs`.
- **Workspace-Wide 1,250-LOC Ceiling (`no_workspace_source_file_exceeds_1250_lines`):** decomposed all 24 workspace non-test `.rs` files above 1,250 LOC (plus `features/mod.rs` → `features/{mod,tests}.rs`) across `clarp-host`, `clarp-kernel`, `clarp-actor`, `clarp-backend`, and `clarp-shim` into cohesive SRP submodules with zero public or crate API breakage:
  - `clarp-host`: `heard/{mod,routes}.rs`, `keeper/{mod,world,run_loop,tests}.rs`, `connector/{mod,tests}.rs`, `pusher/{mod,android_lanes,read_tests}.rs`, `kept/{mod,tests}.rs`, `config/{mod,tests}.rs`, `agent/lifecycle/{mod,dormant}.rs`, `unkept.rs` + `unkept_{tests,port_tests}.rs`, `session_history/{mod,tests}.rs`, `availability/{mod,tests}.rs`, `org/{mod,tests}.rs`, `features/{mod,tests}.rs`.
  - `clarp-kernel`: `live_call/{mod,snapshot,tests}.rs`, `quota_near/{mod,tests}.rs`, `tools/cells/{mod,collab}.rs`, `rings/live/{mod,session}.rs`, `oracle/conversation/{mod,relay}.rs`, `desk/{mod,state}.rs`, `explain.rs` + `explain/{named,tests}.rs`, `explain/shapes/{mod,templates,tests}.rs`, `jobs/{mod,tests}.rs`, `calls/{mod,book}.rs`.
  - `clarp-actor`: `fork/{mod,projection,tests}.rs`.
  - `clarp-backend`: `past/{mod,confinement_tests}.rs`.
  - `clarp-shim`: `agy_acp.rs` + `agy_acp/{stream,tests}.rs`.
- **SOLID Isolation Guard & Runner:** expanded `standalone_feature_crates_never_depend_on_host_or_axum` to enforce all **11** standalone feature crates (10 zero-Tokio pure sync crates), tightened the workspace crate floor to `>= 29`, tightened the source-file ceiling to **1,250 LOC**, and added `voice` and `goals` to `server-rs/tools/test-feature`.
- **Dependency-Graph Hygiene:** audited workspace duplicates via `cargo tree -d` and upgraded `clarp-host`'s `[dev-dependencies]` parser from `syn 2` → `syn 3` (already pinned at `3.0.10` across all workspace proc-macros), eliminating the duplicate `syn v2.0.119` crate and duplicate `quote` compilation edge from `--all-targets` builds with zero runtime behavior change.

### Host Wave 4: `clarp-feature-sdk`, 1,000-LOC Workspace Ceiling & SQLite/Search Hot-Path Wins (29 → 30 Crates)

- **`clarp-feature-sdk` (30th workspace crate; depends ONLY on `clarp-protocol` + `serde`, zero `clarp-host`/`axum`/`tokio`):** extracted `EventPrefixPolicy` (`EventKinds`), `EventOverlap`, `classify_event`, `FeatureDescriptor`, `FeatureManifestEntry`, `RegistrySpec`, `CatalogViolation`, `SourceLineAuditReport`, and `FeatureBoundaryAudit` out of `clarp-host/src/features/`. Wired `clarp-host/src/features/{mod,tests}.rs` directly onto `clarp-feature-sdk` (`CATALOG_DESCRIPTORS` projected at compile time from `CATALOG`; `HostFeatureRegistry::manifest_entries()` exposed) and added `sdk` to `server-rs/tools/test-feature` and `--all`.
- **Workspace-Wide 1,000-LOC Ceiling (`no_workspace_source_file_exceeds_1000_lines`):** decomposed all 42 non-test `.rs` files exceeding 1,000 LOC across `clarp-host`, `clarp-kernel`, `clarp-actor`, `clarp-backend`, `clarp-shim`, and `clarp-speech` into cohesive SRP submodules (removing old monolith files with `git rm` while preserving `child_commands.rs` exemptions and 100% public/`pub(crate)` APIs; max remaining non-test file = 997 LOC across all 30 crates):
  - `clarp-speech`: extracted `chirp_tests.rs`, `whisper_tests.rs`.
  - `clarp-shim`: `codex_lane_runtime.rs` + `codex_lane_runtime/rpc.rs`, `agy_acp.rs` + `agy_acp/session.rs` (preserving both `child_commands.rs` exempt paths).
  - `clarp-backend`: `agy_acp/{mod,interpreter,tests}.rs`, `past/{mod,codex,agy,native}.rs`.
  - `clarp-actor`: `conversation/anchors_tests.rs`, `fork/{mod,pump}.rs`, `turn_run/{mod,rejoin}.rs`.
  - `clarp-kernel`: `quota/{mod,views,tests}.rs`, `artifacts/decisions/{mod,book}.rs`, `failures_tests.rs`, `accounts/pool/{mod,scheduling}.rs`, `harness_providers/{mod,catalogue,tests}.rs`, `turn_error_tests.rs`, `goals/keeper/{mod,schedule}.rs`, `told_tests.rs`, `goals/wake_tests.rs`, `chip/{mod,budget}.rs`, `oracle/handoffs/{mod,desk}.rs`.
  - `clarp-host`: `launcher_tests.rs`, `session_history/{mod,routes}.rs`, `pusher/{mod,delivery}.rs`, `terminal_tests.rs`, `fleet/delegations/{mod,desk,tests}.rs`, `edge/commands/{mod,dispatch}.rs`, `agent/{mod,setup}.rs`, `hub/{mod,frame}.rs`, `fleet/{mod,ask}.rs`, `calls/desk/{mod,rings}.rs`, `harness_providers/{mod,routes,tests}.rs`, `fleet/lifecycle/{mod,storage}.rs`, `oracle/call/{mod,session}.rs`, `connector/{mod,serve}.rs`, `kept/{mod,watch}.rs`, `packed_tests.rs`, `main.rs` + `boot_support.rs`, `managed_skills/{mod,reconcile}.rs`, `agent/lifecycle/{mod,spool}.rs`, `helper_source_tests.rs`, `agent/view/{mod,glance}.rs`, `library/artifact_routes/{mod,mutations}.rs`.
- **SQLite & Search Hot-Path Performance Wins (Zero Behavior Change):**
  - **Zero-allocation FTS5 ingestion & snippet parsing (`clarp-store-sqlite/src/search/`):** `kept_text` returns `Cow::Borrowed` when no `\x01`/`\x02` sentinels exist; `apply_batch` compares existing `words.text` directly against SQLite's page buffer via `ValueRef` (avoiding up to 32 KiB `String` allocations per updated row); `SearchReader::found` pre-sizes `hits` and borrows snippet strings via `get_ref(6)?.as_str()?` into a byte-slice `parts()` scanner; `json_list` pre-allocates and formats directly via `fmt::Write`.
  - **Batched single-transaction `SearchIndex::forget_many` & cached maintenance statements (`clarp-store-sqlite/src/search/index.rs`, `clarp-host/src/search/{mod,indexer}.rs`):** switched `maintain`, `compact`, and `forget` FTS5 SQL to `prepare_cached` and batched `Indexer::sweep` purge chunks (up to 16 gone agents) into one SQLite transaction + one FTS5 merge/vacuum/checkpoint instead of up to 16 separate transactions and checkpoints.
  - **O(1) search result enrichment (`clarp-host/src/search/query.rs`):** replaced per-hit linear `searched.iter().find(...)` (`O(hits * agents)`) with an `O(1)` `HashMap<&str, &Arc<Member>>` index and exact-capacity `snippet`/`parts`/`positions` builders.
  - **Zero-alloc `client_events` `RETURNING` & `Usage::add`, cached compaction probes, and zero-`Vec<char>` `above()` (`clarp-store-sqlite`):** `expire()`/`trim()` borrow `device` directly from `ValueRef`, `Usage::add` avoids cloning `device` on existing map keys, `probe_log_compaction`/`compact_log` reuse `prepare_cached` across `superseded_kinds` loops, and `above(prefix)` walks `char_indices().rev()` in one allocation.

### Host Wave 5: `clarp-org`, `clarp-vocabulary`, SOLID Zero-Disk HTTP Router Ports & Wire/Cache Hot Paths (30 → 32 Crates)

- **`clarp-org` (31st crate; zero `clarp-host`/`axum`/`tokio`/`ureq`):** extracted organization bundle models (`OrgConfig`, `OrgError`, `OrgRule`, `OrgSkill`, `OrgMcpServer`, `PolicyBundle`, `BundleFetchOutcome`), canonical JSON & Ed25519 signature verification, flexible RFC-4648 base64 codec, SHA-256 skill verification, `EffectivePolicy` tool/domain/STT enforcement, strict MCP config materialization, 3-layer Room prompt shield, outbound egress DLP scrubber, and human attribution formatting out of `clarp-host/src/org/mod.rs` (leaving only the thin `ureq`-backed `OrgBundleClient` poller in `clarp-host`).
- **`clarp-vocabulary` (32nd crate; depends ONLY on `serde` + `serde_json`, zero `clarp-host`/`axum`/`tokio`):** extracted decision-model provider resolution & circuit breaker (`Judge`, `Provider`, `Resolved`), OpenAI/Anthropic/Gemini chat JSON request/response framing, `/judgments/settings` validation & status projection, diagnostic audio-clip binary framing & `(max_count, max_age)` retention eviction, run audit indexing (`Run`, `SessionIndex`, `remember_id`), pack totals, stream audit builder, and git workspace metadata parsers out of `clarp-host/src/vocabulary/{judge,audio,store,compile,workspace}.rs`.
- **SOLID Isolation Guard & Runner (14 Isolated Crates):** bumped `no_workspace_source_file_exceeds_1000_lines` floor to `>= 32` crates, expanded `standalone_feature_crates_never_depend_on_host_or_axum` to enforce all **14** standalone crates (13 zero-Tokio pure sync crates), and registered `org` and `vocabulary` in `server-rs/tools/test-feature`.
- **SOLID Dependency Inversion for Zero-Disk Feature HTTP Router Tests (`tower::ServiceExt::oneshot`):**
  - Inverted 4 optional feature routers behind narrow async port traits with thin `impl ...Port for App` production adapters and generic `routes_for<P: ...Port>() -> Router<P>` builders:
    - `DashboardsPort` (`features/dashboards/routes.rs`) — `/dashboards*`
    - `IntentionsPort` (`features/intentions/routes.rs`) — `/intentions*`
    - `TeamsPort` (`features/teams/routes.rs`) — `/teams*`, `/team-nudging`
    - `OracleHandoffsPort` (`oracle/handoffs.rs`) — `/oracle/handoff`, `/oracle/connect`, `/oracle/handoffs/ack`
  - Added `crates/clarp-host/src/features/router_port_tests.rs` executing real Axum routers against in-memory mock ports via `tower::ServiceExt::oneshot` with **0 disk I/O, 0 SQLite, and 0 live sockets** to verify HTTP status codes, JSON wire contracts, validation errors, auth refusals, 503 storage mapping, and 404 disabled-feature fallthrough in milliseconds.
- **Hot-Path Wire & Cache Performance (Zero Behavior Change):**
  - **Zero-allocation `/log?...&budget=1` byte sizing & in-place truncation (`wire/messages.rs`):** replaced per-row `serde_json::to_vec(row)` heap allocations with a stack `ByteCounter` (`io::Write`) writer, mutated oversized fields and 240-char tool headers in place (`String::truncate`), and eliminated redundant `trace_id.clone()` / placeholder overwrites in `wire::messages::row`.
  - **Zero-allocation `/log` boolean query parsing (`edge/conversation.rs`):** replaced `to_lowercase()` `String` allocations on `include_automated`, `include_tool_details`, and `budget` with `eq_ignore_ascii_case`.
  - **Zero-allocation `Arc<str>` ETags on cached reads (`edge/caches/{snapshot,log,hot_routes,models}.rs`, `edge/{conversation,jobs,agents/handlers}.rs`):** switched cached ETag storage from `String` to `Arc<str>` across all 6 read caches (`CachedSnapshot`, `ScopedCachedSnapshot`, `CachedOneAgent`, `CachedBackgroundJobs`, `CachedLogEntry`, `CachedHotRoute`), removing per-hit heap `String` clones on `/agents/snapshot`, `/agents/{id}`, `/log`, `/background-jobs`, and hot metadata routes, and deduplicated `by_session_any` lookups in `snapshot_ttl_ms`.

### Host Wave 6: `clarp-schedules`, `clarp-skills`, 9 SOLID Zero-Disk HTTP Router Ports & 850-LOC Ceiling (32 → 34 Crates)

- **`clarp-schedules` (33rd crate; zero `clarp-host`/`axum`/`tokio`):** extracted 5-field UTC cron & shortcut parser (`@hourly`, `@daily`, `@midnight`, `@weekly`, `@monthly`), civil-calendar next-run calculator, `Schedule`/`Schedules`/`Made`/`Change` book state machine, and Host-edge HTTP request parsers/validators (`request::{parse_create, parse_toggle, parse_delete_id, parse_patch, normalize_path_id, normalize_list_filter, clamp_poll_interval_ms}`) out of `clarp-kernel/src/schedules.rs` and `clarp-host/src/schedules.rs`. Re-exported as `clarp_kernel::schedules` so `clarp-kernel::janitors` and `schedule_vectors` stay 100% intact with zero duplication.
- **`clarp-skills` (34th crate; pure Layer 3 leaf crate, zero `clarp-host`/`axum`/`tokio`):** extracted `managed_skills` domain rules (`Root`, `Link`, `At`, `Act`, `link_state`, `is_clarp_release_link`, `agy_usable`, `distinct`, `at_start`, `at_start_for`, `settled_releases`, `manifest`/`manifest_noting`, `requirements`, binary-dependency gating, `Facts`, `Refusal`, `health`, `row`/`row_with`, `asked`, `change`, `changed`) and its full parity vector suite (`tests/managed_skills_vectors.rs`) out of `clarp-kernel/src/managed_skills.rs` (934 LOC) and `clarp-host/src/managed_skills/`.
- **SOLID Isolation Guard & Runner (16 Isolated Crates):** bumped `no_workspace_source_file_exceeds_850_lines` floor to `>= 34` crates, expanded `standalone_feature_crates_never_depend_on_host_or_axum` to enforce all **16** standalone crates (15 zero-Tokio pure sync crates), and registered `schedules` and `skills` in `server-rs/tools/test-feature`.
- **Expanded SOLID Mock-Port HTTP Routers (4 → 9 Inverted Routers):**
  - Inverted 5 more feature routers behind narrow async port traits with thin `impl ...Port for App` production adapters and generic `routes_for<P: ...Port>() -> Router<P>` builders:
    - `SchedulesPort` (`schedules.rs`) — `/agent-schedules*`, `/schedules/{*schedule_id}`
    - `ManagedSkillsPort` (`managed_skills/{mod,reconcile}.rs`) — `GET`/`POST /managed-skills`
    - `NativeGoalsPort` (`native_goal_routes.rs`) — `/agent-goal*`
    - `PlansPort` (`plans.rs`) — `/task-plan*`, `/goal-ledger*`
    - `JanitorsPort` (`janitors/{routes,port}.rs`) — `/janitors*`, `/janitor-policy`, `/janitor-triggers*`, `/janitor-runs/*`
  - Added `crates/clarp-host/src/features/router_port_w6_tests.rs` executing all 5 real Axum routers against in-memory mock ports via `tower::ServiceExt::oneshot` with **0 disk I/O, 0 SQLite, and 0 sockets**, covering CRUD/validation/conflict/501/503 contracts and module-off 404 isolation.
- **Workspace-Wide 850-LOC Ceiling (`no_workspace_source_file_exceeds_850_lines`):** extracted `clarp-kernel/src/managed_skills.rs` (934 LOC) into `clarp-skills` and decomposed all 44 remaining non-test `.rs` files exceeding 850 LOC across `clarp-intentions`, `clarp-shim`, `clarp-backend`, `clarp-actor`, `clarp-kernel`, and `clarp-host` (12 inline `*_tests.rs` extractions + 32 cohesive SRP submodule splits; max remaining non-test file `<= 850 LOC` across all 34 crates, preserving 100% public/`pub(crate)` APIs and `child_commands.rs` exemptions).

### Host Wave 7: `clarp-quota`, `clarp-privacy`, `clarp-push`, 14 SOLID Mock-Port HTTP Routers & Hot-Path/Dep Hygiene (34 → 37 Crates)

- **`clarp-quota` (35th crate; deps strictly `serde` + `serde_json`, zero `clarp-host`/`axum`/`tokio`):** extracted quota window normalization (`normalize_used_up`, `round_to_minute`), change-detection signatures (`shown_signature`, `earliest_reset_wake`, `next_look_delay`, `should_wake_sooner`), pool failover & notice cancellation (`SeatFailover`, `VerdictPair`, `pool_cancels`, `shown_reset_for_pool`, `pool_judgment_expiry`), exponential refresh backoff (`ReadBackoff`), held-limit release state machine (`HeldLimits`), credential verification cache (`VerificationCache`), and rollout/auth parsers (`completed_at`, `taken`, `parse_rollout_record`, `extract_chatgpt_tokens`, `claude_oauth_marker`) out of `clarp-host/src/quota/{mod,desk,rows,rollout}.rs`.
- **`clarp-privacy` (36th crate; deps strictly `serde` + `serde_json`, zero `clarp-host`/`axum`/`tokio`):** extracted reader identity & access rules (`Reader`, `AgentPrivacy`, `AsAgentPrivacy`, `may_read`, `read_with`, `refusal_words`, `withheld_message`, `withheld_update`, `reads_about`), JSON/SSE/tool-stdout redaction engine (`Withheld`, `CARRIED`, `WHOSE`, `NAME_KEYS`, `kept_key`, `is_token`), fail-closed route classification table (`Class`, `Names`, `CLASSES`, `class_of`, `effective_class`, `About`, `percent_decode_segment`, `path_segments`, `evaluate_named`), and owner-approval policy cards & wire types (`Asked`, `Change`, `Binding`, `ReadersChange`, `must_ask`, `reader_card`, `binding_card`, `apply_reader_list`) out of `clarp-host/src/bound_privacy/{mod,guard,policy,tools}.rs`.
- **`clarp-push` (37th crate; deps strictly `serde` + `serde_json`, zero `clarp-host`/`axum`/`tokio`):** extracted push framing & priority/push-type metadata (`FrameMeta`, `PushType`, `PushPriority`, `frame_meta`), wire delivery counts (`Counted`, `Rang`), monotonic observation ordering (`Order`), read/ring deduplication (`Reads`, `RingAlerts`), desk-escalation check (`decision_still_waits`), sliding-window badge-wake coalescing/rate-limiter (`BadgeWakePolicy`), device token validation (`validate_device_token`, `token_preview`), bound-agent preview redaction & live-ring row eligibility (`preview_for_agent`, `bound_answered_loc_key`, `failed_extra_fields`, `is_live_ring_eligible_row`), and APNs response/backoff classification (`classify_apns_status`, `retry_backoff_ms`) out of `clarp-host/src/pusher/{mod,delivery,android_lanes}.rs`.
- **SOLID Isolation Guard & Runner (19 Isolated Crates):** bumped `no_workspace_source_file_exceeds_850_lines` floor to `>= 37` crates (all non-test files `<= 850 LOC`), expanded `standalone_feature_crates_never_depend_on_host_or_axum` to enforce all **19** standalone crates (18 zero-Tokio pure sync crates), and registered `quota`, `privacy`, and `push` in `server-rs/tools/test-feature`.
- **Completed SOLID Mock-Port HTTP Router Inversion (9 → 14 Inverted Routers):**
  - Inverted 5 more HTTP routers behind narrow async port traits with thin `impl ...Port for App` production adapters and generic `routes_for<P: ...Port>() -> Router<P>` builders:
    - `VocabularyPort` (`vocabulary.rs`, `vocabulary/port.rs`) — `/judgments/settings`, `/transcription-audio`, `/vocab/*`
    - `OracleControlPort` (`oracle.rs`, `oracle/port.rs`) — `/oracle/status`, `/oracle/contact`, `/oracle/primary`, `/oracle/voice-provider`
    - `CallsPort` (`calls/{routes,port}.rs`) — `/calls`, `/calls/{action}`, `/calls/ring*`
    - `ArtifactsPort` (`library/{mod,port}.rs`) — `/artifacts*`, `/pinned-artifacts`, `/artifact-catalogs/clarp.form/{1,2}`, `/decisions*`, `/attention*`
    - `VoiceCatalogPort` (`voices.rs`, `voices/port.rs`) — `/voice-catalog`, `/tts/providers`, `/voices`, `/agent-voice`, `/voice-preview`, `/cartesia-voices`, `/controller-narration`, `/cartesia-voice-preview`, `/preview`, `/voice-events*`
  - Added `crates/clarp-host/src/features/router_port_w7_tests.rs` executing all 5 real Axum routers against in-memory mock ports via `tower::ServiceExt::oneshot` with **0 disk I/O, 0 SQLite, and 0 sockets**, verifying CRUD, query/body validation, byte-range `200`/`206`/`416` framing, `403`/`409`/`503` error mapping, and disabled-module `404` isolation.
- **Dependency-Graph Hygiene & Hot-Path Performance (Zero Behavior Change):**
  - Audited `cargo tree -d --locked` across all 37 crates: zero avoidable workspace duplicates remain (only 5 upstream transitive major-version splits — `base64` 0.22/0.23, `getrandom` 0.2/0.3, `hashbrown` 0.14/0.17, `miniz_oxide` 0.8/0.9, `webpki-roots` 0.26/1.0 — plus identical-version target-vs-proc-macro/build edges for `libc`, `syn`, `quote`).
  - **Zero-allocation `Cow<'static, str>` on `WireActivity` & `WireLiveActivity` (`wire/snapshot.rs`, `wire/snapshot_types.rs`):** static activity states, actions, summaries, empty tool/file fields, and live headlines borrow `&'static str` directly (avoiding 4–6 heap `String` allocations per agent row per snapshot build), and `wire::summary` reuses `preview_and_parts`.
  - **Stack-allocated read-cache probes (`edge/caches/{mod,snapshot,models}.rs`):** switched `quota_auth_stamps` from a per-poll heap `Vec<Option<FileStamp>>` to a stack `[Option<FileStamp>; 6]`, short-circuited empty-set `Vec` allocations/sorts in `hash_calls_taking`, and replaced `format!("{stamps:?}")` in `model_options_disk_sig` with a zero-allocation streaming `fmt::Write` digest writer.
  - **Zero-clone replay lookups & exact-capacity `plan_history` (`clarp-kernel/src/goals/replay.rs`):** eliminated key `String` clones on occupied `plan.items`, `plan.subgoals`, and `plan.decided_fields` entries during reverse replay, added single-chunk zero-copy move + exact-capacity pre-sizing for `plan_history`, and switched unique-key sorts to `sort_unstable_by_key`.

### Host Wave 8: `clarp-hygiene`, `clarp-search`, `clarp-experience`, 19 SOLID Mock-Port HTTP Routers & 750-LOC Ceiling (37 → 40 Crates)

- **`clarp-hygiene` (38th crate; deps strictly `serde` + `serde_json`, zero `clarp-host`/`axum`/`tokio`):** extracted retention constants (`INITIAL_DELAY`, `SWEEP_EVERY`, `ACTIVE_GRACE`, `TEMP_STALE_AGE`, `HEARD_MAX_*`, `SUB_AGENTS_MAX_*`, `DORMANT_LOG_*`), filename classifiers (`is_heard_temp`, `is_heard_clip`, `split_sub_agent_file`, `is_upload_staging_temp`), deterministic prune planners (`plan_heard_prune`, `plan_sub_agent_prune`, `plan_upload_staging_prune`), dormant-log eligibility/prioritization (`classify_dormant_log`, `plan_dormant_logs`, `should_record_compaction`), and serializable report/summary types (`PrunePlan`, `PruneStats`, `DormantLogSweepStats`, `SharedDbHygieneReport`, `DryRunHygieneReport`) out of `clarp-host/src/storage_hygiene/`.
- **`clarp-search` (39th crate; deps strictly `serde` + `serde_json`, zero `clarp-host`/`axum`/`tokio`):** extracted HTTP query validation & normalization (`Asking`, `NormalizedQuery`, `Whole`, `normalize_query`), FTS5 term escaping/tokenization (`fts_query`), cursor parsing (`parse_cursor`), zero-alloc snippet sentinel stripping (`strip_snippet_sentinels`), UTF-8 text capping (`cap_indexed_text`), JSON list encoding, snippet part parsing & rendering, indexability/resting filters, hub signal classification, and `GET /search` wire response formatting out of `clarp-host/src/search/`.
- **`clarp-experience` (40th crate; deps strictly `serde` + `serde_json`, zero `clarp-host`/`axum`/`tokio`):** extracted threshold & recipient routing (`ExperienceSettings`, `parse_duration_ms`, `parse_recipient_address`, `stalled_after_ms_from_minutes`), check classifiers (queue/wait/sends, open cards, MetricKit & crash counting, scroll-flash build gating, release-hold command classification, managed-skill health), backend turn-failure windowing & folding (`How`, `Ended`, `fold_ended_turns`, `evaluate_backend_findings`), findings-book dedup/1h-retold/clear/daily-summary lifecycle (`Book`, `Row`, `Notice`, `Owed`, `Seen`), and CLI report formatting out of `clarp-host/src/experience_watch/`.
- **SOLID Isolation Guard & Runner (22 Isolated Crates):** bumped `no_workspace_source_file_exceeds_750_lines` floor to `>= 40` crates and ceiling to **750 LOC**, expanded `standalone_feature_crates_never_depend_on_host_or_axum` to enforce all **22** standalone crates (21 zero-Tokio pure sync crates), and registered `hygiene`, `search`, and `experience` in `server-rs/tools/test-feature`.
- **Completed SOLID Mock-Port HTTP Router Inversion (14 → 19 Inverted Routers):**
  - Inverted 5 more HTTP routers behind narrow async port traits with thin `impl ...Port for App` production adapters and generic `routes_for<P: ...Port>() -> Router<P>` builders:
    - `SearchPort` (`search/port.rs`) — `GET /search`
    - `MediaPort` (`media/port.rs`) — `GET`/`POST /media`, `POST /tools/media`, `GET /media/`, `GET /media/deleted`, `POST /media/delete`, `GET`/`DELETE`/`POST /media/{*asset_id}`
    - `OracleDelegationsPort` (`oracle/delegations_port.rs`) — `GET`/`POST /oracle/delegations`, `POST /oracle/delegations/ack`, `POST /oracle/delegations/cancel`
    - `VoiceClipsPort` (`voice/port.rs`) — `GET /audio/`, `GET /audio/{*name}`, `POST /clips/ack`, `GET /clips/recoverable`, `GET /clips/message`, `GET /clips/{clip}/stream`, `GET /clips/{clip}/complete.mp3`
    - `PushDevicesPort` (`push.rs`) — `POST`/`DELETE /devices`, `GET /devices/push-tokens`, `POST /desktop-presence`
  - Added `crates/clarp-host/src/features/router_port_w8_tests.rs` executing all 5 real Axum routers against in-memory mock ports via `tower::ServiceExt::oneshot` with **0 disk I/O, 0 SQLite, and 0 sockets**, verifying CRUD, query/body/path validation, scope/conflict/`410 Gone`/`503` error mapping, and disabled-module `404` isolation.
- **Workspace-Wide 750-LOC Ceiling (`no_workspace_source_file_exceeds_750_lines`):** decomposed all 52 remaining non-test `.rs` files exceeding 750 LOC across `clarp-speech`, `clarp-spool`, `clarp-shim`, `clarp-actor`, `clarp-backend`, `clarp-kernel`, and `clarp-host` (15 inline `*_tests.rs` extractions + 37 cohesive SRP submodule splits, including splitting `clarp-kernel/src/python/folds/` into 3 parts and updating `server-rs/tools/casefold-table.py`; max remaining non-test file `<= 750 LOC` across all 40 crates, preserving 100% public/`pub(crate)` APIs and `child_commands.rs` exemptions).

### Host Wave 9: `clarp-transit`, `clarp-heard`, `clarp-connector`, 22 SOLID Mock-Port HTTP Routers, Registry Parity Guard & Hub/Actor Hot-Path Perf (40 → 43 Crates)

- **`clarp-transit` (41st crate; deps strictly `serde` + `serde_json`, zero `clarp-host`/`axum`/`tokio`):** extracted transit target list & phase predicates (`TARGETS`, `KEPT`, `is_supported_target`, `is_terminal_phase`, `initial_phase`), bounded transit state ledger (`TransitBook`, `TransitRecord`, `Changed`, `Refused`, `CarriedWire`, `RunningTransitView`), carry-budget sizing & Codex context-window selection (`budget_of_tokens`, `CodexWindowConfig`, `codex_context_window`, `effective_carry_budget`), UTF-8 summary truncation (`truncate_summary_markdown`), provider availability judgment & display helpers (`ProviderProbe`, `judge_provider_row`, `version_in`, `model_shown`, `backend_shown`, `backend_unavailable_body`), and transit transcript copy builders (`done_row`, `same_store_done_row`, `same_backend_done_row`, `plain_reason`, `fail_row`) out of `clarp-host/src/agent_transit/`.
- **`clarp-heard` (42nd crate; deps strictly `serde` + `serde_json`, zero `clarp-host`/`axum`/`tokio`):** extracted transcription settings constants & validation (`ENGINE_KEY`, `TURN_TAKING_KEY`, `LONG_FORM_*`, `RETAIN_AUDIO_KEY`, `resolve_default_engine`, `resolve_turn_taking`, `clamp_long_form_threshold`, `parse_settings_body`, `validate_engine_choice`, `validate_turn_taking`, `validate_retain_audio`, `validate_long_form_model`, `validate_long_form_threshold`, `validate_provider_turn_taking`), cloud-speech local-only filter & engine routing helpers (`is_own_engine_alias`, `is_unknown_setting_engine`, `filter_local_only_order`, `build_agent_hearing_entry`, `build_heard_as_view`), utterance/content-length/duration/timeline framing (`extract_utterance_id`, `parse_client_ts`, `parse_content_length`, `normalize_content_type`, `format_duration_ms`, `effective_model_label`, timeline payload builders), idempotent job record helpers, and capabilities/providers/budgets wire builders out of `clarp-host/src/heard/`.
- **`clarp-connector` (43rd crate; deps strictly `serde` + `serde_json`, zero `clarp-host`/`axum`/`tokio`):** extracted relay capability/route schemas (`ConnectorCapabilities`, `ConnectorState`, `RELAY_NETWORK_ROUTE`), auth & duplicate Host-ID registration validation (`validate_relay_auth_requirement`, `validate_unique_host_id`), rapid-flap damping & deterministic jittered redial calculation (`next_consecutive_flaps`, `redial_delay_secs`, `jitter_unit_from_nanos`), secret-free loss telemetry (`Lost`, `IoFailureKind`, `build_opened_telemetry`, `or_none`), WebSocket & Latin-1 header framing (`encode_ws_frame_payload`, `extract_close_reason`, `is_empty_body_mutation`, `latin1_header_text`, `latin1_header_bytes`), and multi-identity `/network/relay` wire status builders (`build_connection_status_wire`, `compose_relay_status_wire`) out of `clarp-host/src/connector/`.
- **SOLID Isolation Guard, Parity Guard & Runner (25 Isolated Crates):** bumped `no_workspace_source_file_exceeds_750_lines` floor to `>= 43` crates (all non-test files `<= 750 LOC`), expanded `standalone_feature_crates_never_depend_on_host_or_axum` to enforce all **25** standalone crates (24 zero-Tokio pure sync crates), registered `transit`, `heard`, and `connector` in `server-rs/tools/test-feature`, and added `feature_catalog_full_parity_and_isolation` verifying 1:1 `Module::OPTIONAL` ↔ `CATALOG` parity, zero duplicate IDs/event prefixes, and zero route-table panics across `all_enabled`, `minimal`, and every single-feature-enabled preset.
- **Expanded SOLID Mock-Port HTTP Routers (19 → 22 Inverted Routers):**
  - Inverted 3 more HTTP routers behind narrow async port traits with thin `impl ...Port for App` production adapters and generic `routes_for<P: ...Port>() -> Router<P>` builders:
    - `TransitPort` (`agent_transit/port.rs`) — `GET`/`POST /agent-transit`
    - `HeardSettingsPort` (`heard/port.rs`) — `GET /transcription-capabilities`, `GET`/`POST /transcription-providers`, `GET /vocab/budgets`, `GET`/`POST /transcription-guidance`, `DELETE /transcription-results/{job}`
    - `ConnectorPort` (`connector/port.rs`) — `GET /network/relay`
  - Added `crates/clarp-host/src/features/router_port_w9_tests.rs` executing all 3 real Axum routers against in-memory mock ports via `tower::ServiceExt::oneshot` with **0 disk I/O, 0 SQLite, and 0 sockets**, verifying status codes, wire contracts, idempotency, conflict/`404`/`503` mapping, and validation errors.
- **Hot-Path SSE Hub, Wire Events & Actor Turn-Pump Optimizations (Zero Behavior Change):**
  - **Hub SSE framing & O(log N) cursor slicing (`hub/frame.rs`, `hub/mod.rs`):** formatted event IDs via a zero-intermediate-heap stack buffer (`format_u64_stack`), moved SSE newline pre-scanning outside `self.recent.lock()`, switched `Hub::show` summary/turns filtering to in-place `Vec::retain` (eliminating intermediate `Value` clones), avoided repeat key `String` allocations in `availability_moved` / `waiting_for_user`, and replaced O(N) linear ring-buffer scans in `subscribe`/`resume` with O(log N) `partition_point` + exact-capacity `Vec::with_capacity`.
  - **Per-subscriber SSE loop & wire events (`edge/events.rs`, `wire/events/{mod,queue}.rs`):** eliminated steady-state `String` clones on `read_under` visibility checks and heartbeat formatting, deduplicated `session` lookup in `rows_of`, made `wire::events::waits_for` zero-allocation, removed redundant `reconnecting`/`waiting_for`/`trace_id` evaluations and clones in `wire::events::state`, and borrowed `queue_item` text directly without extra cloning.
  - **Actor turn-pump hot loop (`clarp-actor/src/pump/{mod,finish}.rs`):** deduplicated `read.records.iter().any(is_final)` per window, eliminated per-window `live.launch_model` `String` cloning on the non-error streaming path, reused `live.last_row` / `separate.closes` `String` capacity via `clear` + `push_str`, avoided repeat `call.id` clones in `first_written` / `counted` map lookups, and short-circuited empty `res.shown` draft scans.
