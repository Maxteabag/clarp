# Rust Desktop Modularization Architecture

**Status:** Canonical Desktop Reference  
**Scope:** `desktop-rs/` (7-crate Cargo workspace)  
**Related:** [`host-modularization.md`](host-modularization.md), [`pod-feature-contract.md`](pod-feature-contract.md), [`state-and-boundaries.md`](state-and-boundaries.md), `docs/compatibility.md`

---

## 1. Workspace Dependency DAG (7 Crates)

`desktop-rs/` is organized as a 7-crate Cargo workspace (Rust edition 2024) arranged in strict acyclic layers. Layers 0–3 (`clarp-core`, `clarp-net`, `clarp-input`, `clarp-engine`, `clarp-presenter`) carry zero UI toolkit, `slint-build`, or window-system dependencies, so protocol parsing, feature reconciliation, modal Vim/keymap input handling, networking, engine state transitions, and feature view-model projections compile and unit-test headlessly without Slint.

```mermaid
flowchart TD
    subgraph L0["Layer 0: Pure Domain, Protocol & Feature Contract"]
        core["clarp-core"]
    end

    subgraph L1["Layer 1: Async Network & Pure Input"]
        net["clarp-net"]
        input["clarp-input"]
    end

    subgraph L2["Layer 2: Toolkit-Free Application Engine"]
        engine["clarp-engine"]
    end

    subgraph L3["Layer 3: Headless Presenter & SOLID Engine Ports"]
        presenter["clarp-presenter"]
    end

    subgraph L4["Layer 4: Slint Desktop Shell & Component Lab"]
        slint_app["clarp-slint"]
        lab["clarp-component-lab"]
    end

    net --> core
    input --> core
    engine --> core
    engine --> net
    presenter --> core
    presenter --> engine
    slint_app --> core
    slint_app --> net
    slint_app --> engine
    slint_app --> input
    slint_app --> presenter
    lab --> core
```

### Crate Inventory by Layer

| Layer | Crate | Path | Internal Dependencies | Responsibility |
| --- | --- | --- | --- | --- |
| 0 | `clarp-core` | `desktop-rs/core` | *(none)* | Pure, network- and toolkit-free domain logic: canonical module keys (`modules.rs`), `PodDesktopFeature` + `DesktopFeatureRegistry` + `features::catalog()`, typed preferences (`prefs/`), native form validation (`render_spec/`), org wire protocol & builders (`org_client/`), conversations, roster, panes, stories, Markdown, i18n, reading themes, UI text rubric |
| 1 | `clarp-net` | `desktop-rs/net` | `clarp-core` | Async HTTP (`reqwest`), SSE event stream (`sse.rs`), WebSocket agent terminal (`terminal.rs`), OS secret store (`credentials/`), pairing, and `pod-org-host` HTTP/SSE client (`org.rs`) |
| 1 | `clarp-input` | `desktop-rs/input` | `clarp-core` | Pure-Rust, zero-Slint, zero-Tokio, zero-Engine input layer: modal Vim Normal-mode state machine, counts, leader sequences, which-key hints, ex-command parser/completer, smart-case transcript search (`vim/`), plus context-hierarchical keyboard map, chord parsing & normalization (`NamedKey`/`KeyInput`/`normalize_chord`), double-press tracking, clash detection, and JSON profile import/export (`keymap/`) |
| 2 | `clarp-engine` | `desktop-rs/engine` | `clarp-core`, `clarp-net` | Single-threaded UI-agnostic application controller (`Engine`): multi-Host peers, connection lifecycle & outage recovery, roster/archive sync, conversation log caching & eviction, SSE feature filtering, data-requirement gating, live turn projection, queues, notifications, updates, teams, intentions, dashboards, voice, and search |
| 3 | `clarp-presenter` | `desktop-rs/presenter` | `clarp-core`, `clarp-engine` | Pure-Rust, zero-Slint, zero-Tokio headless presentation layer with 14 segregated SOLID engine-read ports (`ports.rs`, `engine_adapters.rs`): Agent Profile & Backend Transit (`profile/`), Artifact cards & details (`artifacts/`), Artifact side panel routing/citations/diff/zoom (`artifact_panel.rs`), Native `render_spec` forms & v2 SVG chart geometry (`forms/`), Live-turn projection, history folding, shimmer & `Pacer` reveal (`live/`), Stories viewer projection & key classification (`stories.rs`), Unasked scroll-motion detection (`unasked/`), Updates & HTML-to-Markdown (`updates.rs`), Teams hierarchy (`teams.rs`), Processes (`processes.rs`), Dashboards surface projection & bridge (`dashboards.rs`), Intentions (`intentions.rs`), Organization governance (`org.rs`), Triage & snoozes (`triage.rs`), Settings fuzzy search/stepping/formatters (`settings.rs`), Command & Settings catalogue entries (`catalogue/`), Mentions filtering/ranking/replacement (`mentions.rs`), Agent launch form projection & validation (`launch.rs`), Publications cards & filtering (`publications.rs`), Quick-summon filtering & context projection (`quick_summon.rs`), module-gated NavRail badges (`badges.rs`), and granular hot-path `RefreshPlan` classification (`refresh.rs`) |
| 4 | `clarp-slint` | `desktop-rs/slint-app` | `clarp-core`, `clarp-net`, `clarp-engine`, `clarp-input`, `clarp-presenter` | Production Slint desktop binary (`clarp-slint`): Boot Composition Root (`src/composition.rs`), app lifecycle (`src/app/`), thin Slint `KeyEvent` <-> `clarp-input` adapter (`src/keymap.rs`), data-driven `NavRail`/`Sidebar`, feature bridges (`ui/features/`), pure-props `ui/kit/`, thin Slint view bindings delegating projection to `clarp-presenter`, platform audio/webview/tray integrations, and feature-gated headless E2E driver (`--features e2e`) |
| 4 | `clarp-component-lab` | `desktop-rs/component-lab` | `clarp-core` | Isolated headless software-rendered UX component lab and pixel-symmetry auditor reusing production Slint UI components from `slint-app/ui/` (22 rendered stories + `--probe-links` hit-test verifier) without instantiating `clarp-engine` or networking |

### Fast Headless Testing Workflow (`desktop-rs/tools/test-fast`)

Because `clarp-core`, `clarp-net`, `clarp-engine`, `clarp-input`, and `clarp-presenter` have zero `slint` or `slint-build` dependencies, modal input handling, keymap resolution, feature logic, view-model projection, sorting, filtering, module-gating, and refresh planning can be unit-tested without compiling `.slint` files or linking GUI backends:

```bash
desktop-rs/tools/test-fast
```

`test-fast` runs `cargo test --locked -p clarp-core -p clarp-net -p clarp-engine -p clarp-input -p clarp-presenter` (automatically delegating to `buildbox-cargo` on developer machines or running natively in CI) and prints wall-clock elapsed time. `clarp-input` + `clarp-presenter` alone run **172 fast zero-Slint unit tests in ~0.1s**. Presenter tests inject lightweight in-memory fakes for all 14 segregated read ports (`ProfileDataPort`, `UpdatesDataPort`, `TeamsDataPort`, `ProcessesDataPort`, `IntentionsDataPort`, `BadgeSummaryPort`, `SavedHostsPort`, `MentionDataPort`, `LaunchDataPort`, `PublicationsDataPort`, `DashboardsDataPort`, `QuickSummonDataPort`, `StoriesDataPort`, and `LiveDataPort`) rather than booting an `Engine` or Tokio runtime.

---

## 2. Feature Composition: `PodDesktopFeature`, `DesktopFeatureRegistry`, and `composition.rs`

All core and optional Desktop capabilities are composed through **Inversion of Control** in `desktop-rs/core/src/features/` and wired once at startup in `desktop-rs/slint-app/src/composition.rs`.

### `PodDesktopFeature` Contract (`core/src/features/mod.rs`)

Every Desktop module implements `PodDesktopFeature: Send + Sync`:

- **Identity & metadata:** `id() -> ClarpModule`, `is_core() -> bool`, and `descriptor() -> FeatureDescriptor`.
- **Declarative slots on `FeatureDescriptor`:**
  - `nav_item` / `extra_nav_items`: `NavRailItemSpec` entries defining placement (`NavPlacement::Primary` or `NavPlacement::Footer`), deterministic sort `order`, icon key, label, `NavRailAction::Surface` or `NavRailAction::Command`, optional reactive `NavBadgeKind` (`Artifacts`, `Attention`, `IntentionsAttention`), shortcut hint, and optional `in_sidebar_footer` projection.
  - `commands`: `CommandSpec` entries gating keyboard shortcuts and the `Ctrl+K` command palette.
  - `settings_section`: optional `SettingsSectionSpec` gating Settings sections by canonical key (e.g. `"VOICE & AUDIO"`, `"NOTIFICATIONS"`).
  - `sse_event_kinds`: Host SSE event `type` names owned by the module.
  - `artifact_kinds`: artifact kinds rendered or handled by the module.
  - `data_requirements`: shared Host feeds needed while active (`FeatureDataRequirement::ArtifactsFeed`, `TranscriptionCapabilities`, `VoicePlayback`).
  - `cross_host_enabled`: when `true` (e.g. `Updates`, `Stories`), multi-Host reconciliation enables the feature if **any** connected Host supports it.
- **Registration & teardown:** `register(&self, reg: &mut FeatureRegistrar) -> Box<dyn FeatureTeardown>` registers the descriptor's contributions and returns a teardown handle invoked when the feature is dynamically toggled off.

### `DesktopFeatureRegistry` Reconciliation (`core/src/features/registry.rs`)

1. `DesktopFeatureRegistry::from_catalog()` loads all 20 modules from `features::catalog()` and immediately activates the 3 always-on core modules (`Chats`, `Core`, `Settings`).
2. `reconcile_for_settings(&settings, primary_host, all_hosts)` computes the effective enabled set via `resolve_enabled_modules`, intersecting local module preset/toggles (`Minimal`, `Standard`, `Full`, or custom overrides) with the primary Host's `/server-info` `HostModuleManifest` (or the union of connected Hosts for `cross_host_enabled` features).
3. `reconcile(&enabled)` enforces three invariants:
   - Core modules are never disabled.
   - Reconciling with the same effective set is a strict no-op (zero teardowns, zero re-registrations).
   - Newly disabled features tear down first in **reverse registration order**; newly enabled features register in **deterministic catalog order**; materialized slot snapshots (`nav_items`, `commands`, `settings_sections`, `sse_event_kinds`, `artifact_kinds`, `data_requirements`) rebuild atomically.

### Canonical Catalog (`core/src/features/catalog.rs` — All 20 Modules)

| Module (`ClarpModule::*`) | Tier | Nav Items (Placement / Order) | Sidebar Footer | Commands | Settings Section | Data Requirements | Cross-Host |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `Chats` | Core | `nav.chats` (Primary, 0) | No | `chats` | `CHATS` | — | No |
| `Core` | Core | `nav.search` (Primary, 10), `nav.artifacts` (Primary, 20), `nav.interaction-mode` (Footer, 950) | No | `search-messages`, `toggle-artifacts`, `toggle-interaction-mode` | `HOST` | — | No |
| `Settings` | Core | `nav.settings` (Footer, 1000) | Yes (`sidebar-settings`) | `settings` | `ALL SETTINGS` | — | No |
| `Updates` | Baseline | `nav.updates` (Primary, 100) | Yes (`sidebar-updates`) | `updates`, `next-attention` | — | `ArtifactsFeed` | Yes |
| `Notifications` | Baseline | — | No | — | `NOTIFICATIONS` | — | No |
| `Organization` | Optional | `nav.organization` (Primary, 140) | No | `organization` | — | — | No |
| `Intentions` | Optional | `nav.intentions` (Primary, 110) | No | `intentions` | — | `ArtifactsFeed` | No |
| `Dashboards` | Optional | `nav.dashboards` (Primary, 120) | No | `dashboards` | — | `ArtifactsFeed` | No |
| `Teams` | Optional | `nav.teams` (Primary, 130) | Yes (`sidebar-teams`) | `teams` | — | — | No |
| `Voice` | Optional | `nav.voice` (Footer, 900) | No | `talk`, `mute` | `VOICE & AUDIO` | `TranscriptionCapabilities`, `VoicePlayback` | No |
| `Calls` | Optional | — | No | — | — | `TranscriptionCapabilities` | No |
| `Oracle` | Optional | — | No | — | — | — | No |
| `Meetings` | Optional | — | No | — | — | `TranscriptionCapabilities` | No |
| `Stories` | Optional | — | No | — | — | `ArtifactsFeed` | Yes |
| `Goals` | Optional | — | No | — | — | `ArtifactsFeed` | No |
| `Janitors` | Optional | — | No | — | — | — | No |
| `Podcasts` | Optional | — | No | — | — | `ArtifactsFeed` | No |
| `CarMode` | Optional | — | No | — | — | — | No |
| `Watch` | Optional | — | No | — | — | — | No |
| `Flic` | Optional | — | No | — | — | — | No |

### Boot Composition Root (`slint-app/src/composition.rs`)

`composition.rs` is the sole composition root in `clarp-slint`:

- `composition::new_registry()` builds `DesktopFeatureRegistry::from_catalog()`.
- `composition::reconcile(app, window)` reconciles `app.features` against `engine.settings()`, `engine.host_modules()`, and `engine.all_host_modules()`, projects active primary, footer, and sidebar-footer `RailItem` models into `NavBridge` via `sync_nav_models`, and automatically retreats `window.set_surface("chats")` (clearing hidden surfaces) whenever `registry.fallback_surface(current)` reports that the active surface was disabled.

### Engine SSE Event Filtering & Data Requirements (`engine/src/`)

`Engine` owns its own `DesktopFeatureRegistry` instance reconciled on construction, preference reloads (`reload_preferences`), and `/server-info` updates (`Engine::reconcile_features()`):

- **SSE Event Filtering (`engine/src/sse.rs`):** `Engine::handle_sse` inspects every incoming `SseSignal::Event(event)` and drops it immediately if `!self.features.is_sse_event_allowed(kind)`. Events owned by an inactive catalog module (e.g. `"audio"`, `"tts-error"`, `"intention-updated"`, `"dashboard-updated"`, `"story-updated"`, `"attention-updated"`) are discarded before reaching any feature handler, while core and additive unknown events pass through per contract.
- **Data Requirements (`engine/src/state.rs`, `host_status.rs`, `voice.rs`, `updates.rs`):** Network fetches for shared feeds are gated declaratively through `Engine::has_data_requirement`:
  - `needs_artifacts_and_attention_feed()` (`FeatureDataRequirement::ArtifactsFeed`) gates `/artifacts` and `/attention`.
  - `needs_transcription_capabilities()` (`FeatureDataRequirement::TranscriptionCapabilities`) gates `/transcription-capabilities`.
  - `needs_voice_playback()` (`FeatureDataRequirement::VoicePlayback`) gates `/tts/providers` and `/clips/recoverable`.

---

## 3. UI Architecture: Data-Driven Navigation, Feature Bridges, `ui/kit/`, and Modular Splits

### Data-Driven `NavRail` & `Sidebar` Footer

Neither `nav_rail.slint` nor `sidebar.slint` contains per-module boolean visibility flags. Both bind directly to reactive `[RailItem]` models exposed by `NavBridge` (`slint-app/ui/features/nav_bridge.slint`):

- `NavBridge.primary-items` renders the top navigation rail group.
- `NavBridge.footer-items` renders the bottom utility rail group.
- `NavBridge.sidebar-footer-items` renders the compact sidebar footer when the left rail is hidden.

### Feature Bridges (`slint-app/ui/features/`)

To keep `AppWindow` (`ui/app.slint`, ~595 LOC) free of feature-specific state bloat, feature surfaces and overlays communicate through dedicated Slint `export global` bridges re-exported from `app.slint`:

| Bridge File | Global | Domain |
| --- | --- | --- |
| `ui/features/nav_bridge.slint` | `NavBridge` (`RailItem`) | Data-driven `NavRail` and `Sidebar` footer item models |
| `ui/features/updates_bridge.slint` | `UpdatesBridge` | Attention, jobs, and artifacts updates surface |
| `ui/features/teams_bridge.slint` | `TeamsBridge` | Teams surface, members, messages, and create/edit dialogs |
| `ui/features/preview_bridge.slint` | `PreviewBridge` | App update preview panel and release version switching |
| `ui/features/processes_bridge.slint` | `ProcessesBridge` | Running jobs and helper processes popover |
| `ui/features/keymap_bridge.slint` | `KeymapBridge` | Key bindings editor rows, filter, profile JSON, and actions |
| `ui/features/report_bridge.slint` | `ReportBridge` | Report view, image viewer, and block viewer overlays |
| `ui/features/connection_bridge.slint` | `ConnectionBridge` | Host connection/pairing dialog and saved-host repair |
| `ui/features/dialogs_bridge.slint` | `DialogsBridge` | Help overlay and select-text modal state |

Overlay mounting is separated out of `app.slint` into `ui/chrome_overlays.slint` (`ShortcutBar`, `ErrorBanner`, `VimWhichKey`, `HelpOverlay`, `SaveToast`) and `ui/app_overlays.slint` (`AppOverlays`).

### Pure-Props `ui/kit/` & `clarp-component-lab`

Reusable visual primitives live under `slint-app/ui/kit/` as pure-props Slint components (depending only on `theme.slint` tokens, never on feature globals or `AppWindow`):

- `ui/kit/buttons.slint`: button primitives (`GhostButton`, `ActionButton`, icon buttons).
- `ui/kit/cards.slint`: card surface containers and borders.
- `ui/kit/chips.slint`: `KeyHint`, badges, and pill tags.

`clarp-component-lab` compiles and software-renders production Slint components directly from `slint-app/ui/` into PNG snapshots for visual inspection and pixel-symmetry audits without booting a Host or `clarp-engine`. It is permanently gated in `.github/workflows/desktop-checks.yml` (`checks` job, `Component lab link probe and symmetry gate`), which builds `clarp-component-lab`, verifies all `--probe-links` hit-test cases (`hits > 0`), renders all 22 component stories (including `nav-rail`, `quick-summon`, `dashboard-metric-card`, `intention-card`, and `launch-check-pill`) to PNG + `symmetry-report.json`, and enforces pixel symmetry across the core pill and `ui/kit/` primitives.

### Cohesive Submodule Structure (<= 850 LOC Ceiling)

Large Rust and Slint subsystems are decomposed into focused submodules with 100% re-exports at their canonical entrypoints:

- **`clarp-core`:** `core/src/org_client/{mod,models,http,http_rooms,parse,tests}.rs`, `core/src/prefs/{mod,specs,specs_extra,io,schema}.rs`, `core/src/render_spec/{mod,schema,validate,responses,tests}.rs`, `core/src/panes/{mod,node,navigation,store}.rs`, `core/src/stories/{mod,extract,tests}.rs`, `core/src/live_present/{mod,arrange,entries,tests}.rs`, `core/src/roster/{mod,types,tests}.rs`, `core/src/text/{mod,reports,tests}.rs`, `core/src/notify_events.rs` + `notify_events_tests.rs`, and `core/src/conversation/{mod,helpers,rows,tests}.rs`.
- **`clarp-net`:** `net/src/api.rs` + `net/src/api/{execute,media_range,tests}.rs`, plus `sse.rs`, `terminal.rs`, `org.rs`, `credentials/`.
- **`clarp-input`:** `input/src/lib.rs`, `input/src/vim/{mod,tests}.rs`, and `input/src/keymap/{mod,defaults,editing,tests}.rs`.
- **`clarp-engine`:** `engine/src/lib.rs` (core struct & builders, <= 750 LOC) + `pump.rs`, `state.rs`, `sync.rs`, `conversations.rs`, `replies.rs`, `sse.rs`, `peers/{mod,merge}.rs`, `lifecycle/{mod,actions}.rs`, `updates/{mod,handlers,tests}.rs`, and `publications/{mod,book,tests}.rs`.
- **`clarp-presenter`:** `presenter/src/artifacts/{mod,helpers,card,detail}.rs`, `presenter/src/profile/{mod,navigation,backend_transit}.rs`, `presenter/src/catalogue/{mod,commands,settings_entries}.rs`, `presenter/src/forms/{mod,chart,tests}.rs`, `presenter/src/live/{mod,tests}.rs`, `presenter/src/unasked/{mod,tests}.rs`, plus focused single-responsibility modules (`ports.rs`, `engine_adapters.rs`, `stories.rs`, `mentions.rs` + `mentions_tests.rs`, `launch.rs` + `launch_tests.rs`, `publications.rs`, `dashboards.rs`, `quick_summon.rs`, `artifact_panel.rs`, `updates.rs`, `teams.rs`, `processes.rs`, `intentions.rs`, `org.rs`, `triage.rs`, `settings.rs`, `badges.rs`, `refresh.rs`).
- **`clarp-slint` Rust:** `src/main.rs` + `src/keymap.rs` (thin Slint `KeyEvent` <-> `clarp-input` adapter) + `src/app/{mod,startup,wire,events,refresh,refresh_sidebar,refresh_tests}.rs`, `src/look/{mod,files}.rs`, `src/profile_view/{mod,wire}.rs`, `src/artifact_panel/{mod,viewer,canvas,citations,pdf,zoom,tests}.rs`, `src/artifacts_view/{mod,browser,downloads,navigation,pictures,tests}.rs`, `src/panes/{mod,layout,live,thinking,transcript}.rs`, `src/org_view/{mod,auth,rooms,agents,governance}.rs`, `src/view/{mod,theme,markdown,rows,tests}.rs`, `src/scroll_journal/{mod,tests}.rs`, `src/commands/{mod,dispatch,switcher_ops}.rs`, `src/catalogue/{mod,entries,search,settings,lanes,language,prefs,tests}.rs`, `src/quick_summon/{mod,context,tests}.rs`, `src/launch_view/{mod,start,instant,wire,tests}.rs`, `src/platform/desktop/{mod,scale,notifications,login,tests}.rs`, `src/platform/mpv/{mod,stream,tests}.rs`, and `src/e2e/` (feature-gated behind `--features e2e`).
- **`clarp-slint` UI:** `ui/transcript/{models,blocks,cards,row,overlays}.slint`, `ui/sidebar/{row}.slint`, `ui/artifact_panel/{models,pills,header,aux_tabs,viewers,pdf_viewer}.slint`, `ui/workspace/{models,instant_canvas,pane_header,pane,pane_status,chat_menu_popup}.slint`, `ui/profile/{models,transit}.slint`, `ui/intentions/{models,cards}.slint`, `ui/dashboards/{models,cards}.slint`, `ui/launch/{models,start_dialog}.slint`, `ui/org/{models,connect_tab,workspace_tabs,governance_tabs}.slint`, `ui/artifacts/{models,bodies,forms}.slint`, and `ui/composer/{models,queue_strip,popovers}.slint`.

### Hot-Path Streaming & Refresh Optimizations

- **Granular `RefreshPlan` gating (`presenter/src/refresh.rs`, `slint-app/src/app/refresh.rs`):** Pure `Change::Live` streaming ticks bypass non-chat surface refreshes (`updates`, `stories`, `teams`, `intentions`, `dashboards`, `publications`, `profile`), launch/dialog/quick-summon overlay scans, artifact clock polling, and preference/look lookups.
- **O(1) tail lookup & in-place nested block updates (`slint-app/src/panes/transcript.rs`, `slint-app/src/view/rows.rs`):** `try_fast_live_update` scans `pane.shown` in reverse (`rposition`), pre-sizes target buffers, defers `work_box` clones until signature mismatch, and skips redundant outer `MessageRow` `set_row_data` notifications when `reuse_message_row_models` updates nested `VecModel`s (such as streaming prose `blocks`) in place.
- **Zero-clone Host-down ticks & equality-guarded `Look` updates (`slint-app/src/host_down_view.rs`, `slint-app/src/panes/transcript.rs`, `slint-app/src/look/mod.rs`):** 1-second `refresh_host_down` ticks compute only the 4 Host-down fields via `host_down_view::pane_state` instead of cloning the full 60-field `PaneView`, `header()` converts borrowed `&str` fields directly into `SharedString`, and `look::apply()` guards all `Look`/`Palette`/`AppWindow` writes with equality checks while formatting its layout shape key without intermediate `Vec<String>` allocations.
- **CI integration poll resilience (`engine/tests/common/mod.rs`):** `until_with` uses a 20-second default deadline while still waking immediately via condvar on the fast path, eliminating spurious timeouts on loaded CI runners.

---

## 4. Automated Boundary Guards

Architectural invariants in `desktop-rs/` are enforced by automated Rust tests and CI gates rather than convention alone:

| Guard | Location | What It Enforces |
| --- | --- | --- |
| `catalog_covers_all_canonical_modules_with_unique_nav_ids` | `desktop-rs/core/tests/features.rs` | Every `ClarpModule::ALL` variant has exactly one entry in `features::catalog()` with matching `is_core` flag and globally unique `nav.*` IDs. |
| `full_preset_*` / `standard_preset_*` / `minimal_preset_*` / `dynamic_reconciliation_*` / `teardown_runs_in_reverse_registration_order_without_leaks` | `desktop-rs/core/tests/features.rs` | Verifies preset activation matrices, core-module non-removability, multi-Host union for `cross_host_enabled` features, strict no-op idempotency, and LIFO teardown order. |
| `boundary_zero_scattered_module_enabled_in_core_ui` | `desktop-rs/core/tests/features.rs` | Scans all production `.rs` files in `slint-app/src/` (excluding `composition.rs`, `settings_view.rs`, `catalogue/settings.rs`, and `e2e/`) and forbids `module_enabled` calls; scans all `.slint` files in `slint-app/ui/` and forbids hardcoded per-module visibility flags (`show-updates`, `module-teams`, etc.). |
| `no_desktop_source_file_exceeds_850_lines` | `desktop-rs/core/tests/features.rs` | Walks every non-test, non-e2e `.rs` and `.slint` file across `desktop-rs/{core,net,engine,input,presenter,slint-app,component-lab}` (excluding `target/`, `tests/`, `e2e/`, `tests.rs`, `*_tests.rs`) and fails CI if any source file exceeds **850 lines**. |
| `boundary_input_has_zero_slint_or_gui_or_engine_dependencies` | `desktop-rs/core/tests/features.rs` | Verifies `desktop-rs/Cargo.toml` includes `"input"`, checks `desktop-rs/input/Cargo.toml` against a forbid-list (`slint`, `slint-build`, `clarp-slint`, `clarp-engine`, `clarp-net`, `clarp-presenter`, `i-slint-*`, `wry`, `gtk`, `rfd`, `rodio`, `arboard`, `ksni`, `raw-window-handle`, `tokio`), and scans all `input/src/**/*.rs` files for forbidden toolkit, runtime, or engine imports. |
| `boundary_presenter_has_zero_slint_or_gui_dependencies` | `desktop-rs/core/tests/features.rs` | Verifies `desktop-rs/Cargo.toml` includes `"presenter"`, checks `desktop-rs/presenter/Cargo.toml` against a forbid-list (`slint`, `slint-build`, `clarp-slint`, `i-slint-*`, `wry`, `gtk`, `rfd`, `rodio`, `arboard`, `ksni`, `raw-window-handle`, `tokio`), and scans all `presenter/src/**/*.rs` files for forbidden toolkit or runtime imports. |
| `host_protocol_modules_and_presets_match_desktop_core` | `desktop-rs/core/tests/features.rs` | Cross-layer contract parity test verifying `desktop-rs/core`'s `ClarpModule` wire keys, `CORE`/`STANDARD` sets, `MODULE_MANIFEST_FEATURE`, and `ModulePreset` strings match `server-rs/crates/clarp-protocol/src/modules.rs` whenever the monorepo Host crate is present. |
| `the_desktop_draws_no_text_the_rubric_refuses` | `desktop-rs/core/tests/ui_text.rs` | Parses string literals across all `.rs` and `.slint` sources (including `input/src` and `presenter/src`) and enforces the visual copy rubric (forbidding internal jargon, raw IDs, HTTP status leaks, and unapproved phrasing). |
| `sse_feature_filter_tests` & `engine/tests/modules.rs` | `desktop-rs/engine/src/sse.rs`, `desktop-rs/engine/tests/modules.rs` | Verifies that disabled features drop their owned SSE events at the engine ingress and clear `FeatureDataRequirement` flags across preset changes and Host manifests. |
| `Component lab link probe and symmetry gate` | `.github/workflows/desktop-checks.yml` (`checks` job) | Builds `clarp-component-lab`, runs `--probe-links` asserting hit-test coverage across all markdown/autolink cases, renders all 22 component stories via the headless software renderer, and verifies pixel symmetry on core pill and `ui/kit/` stories. |

---

## 5. Adding a New Desktop Feature Module (Step-by-Step)

1. **Add the canonical module variant in `clarp-core`.**  
   Register the key, aliases, and preset membership on `ClarpModule` in `desktop-rs/core/src/modules.rs` (matching `server-rs/crates/clarp-protocol/src/modules.rs` if Host-backed).

2. **Declare the feature descriptor in `features::catalog()`.**  
   Add a `<feature>_descriptor()` function and register it in `catalog()` inside `desktop-rs/core/src/features/catalog.rs`, declaring its `NavRailItemSpec` (if surfaced in the rail or sidebar footer), `CommandSpec` list, optional `SettingsSectionSpec`, `sse_event_kinds`, `artifact_kinds`, `data_requirements`, and `cross_host_enabled` flag.

3. **Add engine state and gating without scattering module checks.**  
   Put feature engine logic in its own module under `desktop-rs/engine/src/<feature>.rs`. Rely on `Engine::handle_sse`'s registry filter for SSE traffic and `Engine::has_data_requirement(...)` (or `Engine::module_enabled(...)` inside the feature's own engine module) for data fetches.

4. **Create a Slint bridge and view controller.**  
   - Add `desktop-rs/slint-app/ui/features/<feature>_bridge.slint` exporting `<Feature>Bridge` and re-export it from `ui/app.slint`.
   - Build the UI using pure-props primitives from `ui/kit/` in `ui/<feature>.slint` (or a subdirectory `ui/<feature>/` if multi-section) — never add `show-<feature>` or `module-<feature>` booleans to `.slint` files.
   - Add `desktop-rs/slint-app/src/<feature>_view.rs` (or `src/<feature>_view/` submodules) and wire its bridge callbacks from `src/app/wire.rs`. Never call `module_enabled` in core UI files outside `composition.rs` and settings.

5. **Update tests, keep every file <= 850 LOC, and verify.**  
   Update `desktop-rs/core/tests/features.rs` for the new catalog entry and preset expectations, confirm `no_desktop_source_file_exceeds_850_lines`, `boundary_input_has_zero_slint_or_gui_or_engine_dependencies`, `boundary_presenter_has_zero_slint_or_gui_dependencies`, `host_protocol_modules_and_presets_match_desktop_core`, `boundary_zero_scattered_module_enabled_in_core_ui`, and `ui_text` pass via `buildbox-cargo`, and run the `Desktop checks` workflow before landing.
