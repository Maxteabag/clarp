# PodFeature Architecture Contract

**Status:** Canonical Cross-Platform Contract (Wave 1)  
**Scope:** Host (`server-rs/`), Desktop (`desktop-rs/`), iOS (`clarp-ios`), Android (`clarp-android`)  
**Related:** `module_manifest` (Host contract 233), `docs/architecture/state-and-boundaries.md`, `docs/architecture/pod-organizations.md`

---

## 1. Purpose & Design Principle

Pod ships with a minimal, always-on core (`chats`, `settings`, `core`) and a catalog of optional product capabilities (`updates`, `notifications`, `organization`, `voice`, `calls`, `oracle`, `meetings`, `teams`, `stories`, `dashboards`, `goals`, `intentions`, `janitors`, `podcasts`, `carMode`, `watch`, `flic`).

Previously, optional features were guarded by scattered `if moduleEnabled(...)` checks across core UI, navigation bars, state stores, SSE dispatchers, and HTTP routers. That approach couples core to every optional feature, keeps disabled code paths allocated and subscribed, and turns core files into unmaintainable monoliths.

This contract establishes **true Inversion of Control (IoC)** via `PodFeature`:

1. **Core defines generic extension points (slots)** and knows nothing about optional feature types, views, models, or routes.
2. **Each optional feature implements `PodFeature`** in its own module/package/crate and registers its contributions into Core's slots when activated.
3. **One Boot Composition Root** per platform resolves `activeModules = localEnabled ∩ hostManifest` and instantiates/registers **only** enabled features.
4. **Disabled features do not exist at runtime**: they are never constructed, never registered, never polled, never subscribed to SSE events, and allocate zero runtime resources.
5. **Core contains zero feature-name `if` branches**: no `if (moduleEnabled(INTENTIONS))`, no `if moduleEnabled(.dashboards)`, no `if modules.is_enabled(Module::Teams)` inside core UI, navigation, or dispatchers.

---

## 2. Canonical Module Manifest

All four platforms share one canonical module taxonomy aligned with `module_manifest` (Host contract 233).

| Canonical Client ID | Host `/server-info` Key | Accepted Aliases | Tier | Category | Notes |
| --- | --- | --- | --- | --- | --- |
| `chats` | `chats` | `chats` | Core (always on) | — | Cannot be disabled |
| `settings` | `settings` | `settings` | Core (always on) | — | Cannot be disabled |
| `core` | `core` | `core` | Core (always on) | — | Terminals, files, artifacts, processes |
| `updates` | `updates` | `updates` | Standard | Essentials | Deliverables feed & blocking decisions |
| `notifications` | `notifications` | `notifications` | Standard | Essentials | Per-event push/desktop alert rules |
| `organization` | *(standalone)* | `organization`, `org` | Optional (Standard on Desktop) | Workspace | Connects to standalone `pod-org-host`; never gated by personal Host `/server-info` |
| `voice` | `voice` | `voice` | Optional | Voice & Live | Recording, TTS playback, mute controls |
| `calls` | `calls` | `calls` | Optional | Voice & Live | 1:1 & group voice calls |
| `oracle` | `oracle` | `oracle` | Optional | Voice & Live | Live voice delegation & scratchpad |
| `meetings` | `meetings` | `meetings`, `meeting` | Optional | Voice & Live | Hands-free group meeting sessions |
| `teams` | `teams` | `teams` | Optional | Workspace | Multi-agent team grouping & filters |
| `stories` | `stories` | `stories` | Optional | Workspace | 24-hour visual story rings & viewer |
| `dashboards` | `dashboards` | `dashboards` | Optional | Workspace | Custom native & HTML Host dashboards |
| `goals` | `goals` | `goals` | Optional | Workspace | Durable goals, plans & progress sync |
| `intentions` | `intentions` | `intentions` | Optional | Workspace | Tracked user intentions & evidence |
| `janitors` | `janitors` | `janitors` | Optional | Workspace | Scheduled maintenance agents |
| `podcasts` | `podcasts` | `podcasts` | Optional | Workspace | Interactive audio episodes & player |
| `carMode` | `car_mode` | `car_mode`, `carmode`, `car-mode` | Optional | Voice & Live | Driving UI & work-intensity pulses |
| `watch` | `watch` | `watch` | Optional | Accessories | Apple Watch / Wear OS companion |
| `flic` | `flic` | `flic` | Optional | Accessories | Bluetooth Flic Duo button controller |

*Host-only subsystem flag:* `search` toggles `search.db` indexing in Host `[modules]` config and is not a client UI module.

### Presets

| Preset | Modules |
| --- | --- |
| `minimal` | `chats`, `settings`, `core` |
| `standard` | `chats`, `settings`, `core`, `updates`, `notifications` *(Desktop also includes `organization`)* |
| `full` | All 20 client modules (all 19 Host modules on `server-rs`) |

### Manifest Resolution & Legacy-Host Guardrail

```
effectiveEnabled(m) =
    m.isCore
    || (m ∈ localEnabled && hostSupports(m))
```

- **Legacy-Host guardrail:** A client intersects with a Host's `/server-info` `modules` array **only** when `/server-info` explicitly advertises `module_manifest` (in `capabilities.features` or `contract.features["module_manifest"] > 0`) **and** supplies a top-level `modules` array. Older Hosts without `module_manifest` fall back to `localEnabled` alone.
- **Multi-Host clients:** `anyHostSupports(m)` is `true` when no Hosts are connected yet or at least one connected Host supports `m`.
- **`organization` exception:** `organization` targets a standalone `pod-org-host` control plane, so `hostSupports(organization)` is always `true` regardless of personal Host manifests.

---

## 3. Core Extension Points (The Six Slots)

Core exposes six typed registration slots through a `PodFeatureRegistry` (or `FeatureRegistry`). Features register into whichever slots they need during `register(registry)` and receive a teardown handle (or scoped registrar) so Core can cleanly unregister every contribution when the feature is disabled.

### 3.1 `NavigationSlot`

Contributes top-level navigation items (sidebar rail, bottom tab bar) or secondary/overflow destinations (e.g. Chats overflow menu, drawer items).

| Field | Type | Description |
| --- | --- | --- |
| `id` | `String` | Stable unique item ID (e.g., `"nav.updates"`, `"nav.organization"`) |
| `featureId` | `String` | Owning module canonical ID |
| `placement` | `Primary \| Secondary` | `Primary` = tab bar / main rail; `Secondary` = overflow / workspace menu |
| `order` | `Int` | Deterministic sort key (core `chats` = 0, `settings` = 1000) |
| `icon` | `FeatureIcon` | Platform-resolved icon descriptor (SF Symbol / Material icon / vector key) |
| `label` | `String` | Localized display title |
| `badge` | `() -> Int` / `Observable<Int>` | Reactive badge count (0 = hidden) |
| `destination` | `FeatureDestination` | Opaque route/destination rendered by the owning feature |

Core's navigation shell (`NavRail`, `TabBar`, `BottomNavigationBar`, `Chats` overflow menu) iterates `registry.navigationItems(placement)` sorted by `(order, id)`. It never switches on feature names.

### 3.2 `CommandSlot`

Contributes entries to the command palette, keyboard shortcut map, and quick-action pickers.

| Field | Type | Description |
| --- | --- | --- |
| `id` | `String` | Unique command ID (e.g., `"cmd.org.open"`, `"cmd.dashboards.refresh"`) |
| `featureId` | `String` | Owning module canonical ID |
| `title` | `String` | Display label in command palette |
| `keywords` | `List<String>` | Additional search terms |
| `shortcut` | `KeyShortcut?` | Optional keyboard chord (Desktop / iPadOS) |
| `icon` | `FeatureIcon?` | Optional icon |
| `isAvailable` | `() -> Bool` | Dynamic availability predicate (e.g. requires active conversation) |
| `execute` | `(CommandContext) -> Void` | Action handler |

### 3.3 `SettingsSlot`

Contributes settings sections, sub-pages, and preference specs to the Settings screen.

| Field | Type | Description |
| --- | --- | --- |
| `id` | `String` | Unique settings section/page ID (e.g., `"settings.notifications"`) |
| `featureId` | `String` | Owning module canonical ID |
| `group` | `SettingsGroup` | Grouping bucket (`General`, `VoiceAndAudio`, `Workspace`, `Companions`, `Advanced`) |
| `order` | `Int` | Deterministic sort order within group |
| `title` | `String` | Row/section title |
| `subtitle` | `String?` | Optional reactive/static summary |
| `icon` | `FeatureIcon` | Leading icon |
| `destination` | `SettingsDestination` | Opaque settings page or inline preference descriptors |

Core's `Settings` home iterates `registry.settingsSections()` rather than branching on `isSettingsPageVisible(page)`.

### 3.4 `ArtifactRendererSlot`

Maps artifact `type` strings (e.g. `"dashboard"`, `"podcast"`, `"story"`, `"goal"`, `"intention"`) to card and detail renderers.

| Field | Type | Description |
| --- | --- | --- |
| `id` | `String` | Unique renderer registration ID |
| `featureId` | `String` | Owning module canonical ID |
| `artifactTypes` | `Set<String>` | Artifact `type` values handled by this renderer |
| `priority` | `Int` | Tie-breaker if multiple renderers match (higher wins, default 0) |
| `renderCard` | `(ArtifactPayload, RenderContext) -> View` | Compact card renderer for feeds / chat timelines |
| `renderDetail` | `(ArtifactPayload, RenderContext) -> View` | Full-screen or sheet detail renderer |

When no feature renderer is registered for an artifact's `type`, Core falls back to its generic `CoreArtifactCard` without checking whether a feature is disabled.

### 3.5 `EventBusSlot`

Subscribes a feature to Host SSE events and client lifecycle hooks.

| Hook | Signature | Description |
| --- | --- | --- |
| `subscribedSseEventTypes` | `Set<String>` | Exact SSE `type` strings this feature consumes (e.g. `"goal-updated"`, `"oracle-handoff"`) |
| `onSseEvent` | `(SseEventEnvelope) -> Void` | Invoked only for types in `subscribedSseEventTypes` |
| `onTurnFinished` | `(TurnFinishedEvent) -> Void` | Invoked when an agent turn completes |
| `onSessionChanged` | `(SessionChangedEvent) -> Void` | Invoked on active session switch / creation / archive |
| `onHostConnected` | `(HostConnectionEvent) -> Void` | Invoked when a Host connects or updates `/server-info` |

**Zero-waste SSE filtering:** Because every active feature declares its `subscribedSseEventTypes`, Core computes the union of active subscriptions (`coreSseTypes ∪ registry.subscribedSseEventTypes()`). Any incoming SSE frame whose `type` is outside that union is dropped **off the main thread before JSON decoding** — eliminating hardcoded `ignoredSSEEventTypes` `if (!isEnabled(...))` chains!

Similarly, shared data feeds (such as `/artifacts` + `/attention` or `/transcription-capabilities`) are requested via declared **capability demands** (`FeatureDataRequirement`: `ARTIFACTS_FEED`, `TRANSCRIPTION_CAPABILITIES`, `VOICE_PLAYBACK`) on `PodFeature` rather than core checking a hardcoded list of module names.

### 3.6 `HostModuleSlot` (Server-Side — `server-rs` Only)

Each optional Host subsystem implements `HostFeatureModule` and registers into the Host boot composition root:

| Contribution | Type | Description |
| --- | --- | --- |
| `module` | `Module` | Canonical Host `Module` enum variant |
| `routes` | `Router<AppState>` | Axum sub-router mounted only when enabled (disabled routes return `404` or `501` via a single generic fallback, never per-handler `if`) |
| `migrations` | `Vec<Migration>` | SQLite schema migrations applied only when the module is active |
| `workers` | `Vec<Box<dyn BackgroundWorker>>` | Background tasks/timers spawned with a cancellation token only when enabled |
| `capabilities` | `Vec<(&'static str, u32)>` | Extra `/server-info` capability flags contributed by this module |
| `agent_hooks` | `Option<AgentPromptHook>` | Skill links, tool schemas, or system-prompt fragments injected only when active |

---

## 4. Platform-Specific Contracts

### 4.1 Host (Rust — `server-rs`)

```rust
pub trait HostFeatureModule: Send + Sync {
    /// Canonical module identifier.
    fn id(&self) -> Module;

    /// Optional Axum sub-router mounted into the Host HTTP app.
    fn routes(&self) -> Option<axum::Router<AppState>> { None }

    /// Optional database migrations owned by this module.
    fn migrations(&self) -> &'static [Migration] { &[] }

    /// Spawn background workers using the provided cancellation token.
    fn spawn_workers(&self, _ctx: &HostWorkerContext) -> Vec<tokio::task::JoinHandle<()>> {
        Vec::new()
    }

    /// Extra `/server-info` capability entries advertised when this module is active.
    fn capabilities(&self) -> &'static [(&'static str, u32)] { &[] }

    /// Optional agent skill/prompt hook contributed when active.
    fn agent_hook(&self) -> Option<Box<dyn AgentPromptHook>> { None }
}
```

**Host Boot Composition Root (`server-rs/crates/clarp-host/src/bootstrap.rs`):**
1. Resolve `ModulesConfig` from CLI / env / `config.toml`.
2. Build the catalog of `Box<dyn HostFeatureModule>` factories.
3. For each factory where `config.is_enabled(factory.id())`, construct the module, run its migrations, merge its `Router`, register its capabilities and agent hooks, and spawn its workers.
4. Disabled modules are never constructed; their SQLite databases/tables are not opened, their routes are not mounted, and their background tasks are never spawned.

### 4.2 Desktop (Rust / Slint — `desktop-rs`)

```rust
pub trait PodFeature: Send + Sync {
    fn id(&self) -> ClarpModule;
    fn data_requirements(&self) -> &'static [FeatureDataRequirement] { &[] }

    /// Register slots into the scoped registrar. Returning a handle allows
    /// clean teardown when the feature is dynamically toggled off.
    fn register(&self, reg: &mut FeatureRegistrar) -> Box<dyn FeatureTeardown>;
}

pub trait FeatureTeardown: Send + Sync {
    fn teardown(self: Box<Self>);
}
```

- `FeatureRegistry` lives in `desktop-rs/core/src/feature_registry.rs` and owns active `NavItem`s, `Command`s, `SettingsSection`s, `ArtifactRenderer`s, and `EventBus` subscribers.
- The Slint UI shell binds its `NavRail`, `CommandPalette`, and `SettingsView` directly to `VecModel`s projected from `FeatureRegistry`.

### 4.3 iOS (Swift — `clarp-ios`)

```swift
@MainActor
protocol PodFeature: AnyObject {
    var module: ClarpModule { get }
    var dataRequirements: Set<FeatureDataRequirement> { get }

    /// Register all UI, command, settings, artifact, and event contributions.
    /// Returns a cancellable/teardown token invoked when the feature is disabled.
    func register(into registrar: FeatureRegistrar) -> AnyFeatureTeardown
}

@MainActor
protocol FeatureFactory: Sendable {
    var module: ClarpModule { get }
    func makeFeature(dependencies: FeatureDependencies) -> any PodFeature
}
```

- Notice the **factory pattern**: `PodFeatureRegistry` holds lightweight `FeatureFactory` descriptors for all optional features, and calls `factory.makeFeature(dependencies:)` **only** when `module` enters the active set. When disabled, `teardown()` runs and the feature instance is released (`deinit` frees all observers/tasks/stores).

### 4.4 Android (Kotlin — `clarp-android`)

Lives in a pure-Kotlin `:feature-api` Gradle module (zero Android framework / Compose / `:app` dependencies so both `:core`, `:feature-*`, `:app`, and JVM unit tests can depend on it without cycles):

```kotlin
interface PodFeature {
    val id: ClarpModule
    val dataRequirements: Set<FeatureDataRequirement> get() = emptySet()

    /**
     * Register all contributions for this feature into [registrar].
     * Any registrations made through [registrar] are automatically tracked and
     * removed on teardown; return an optional [FeatureTeardown] for custom
     * cleanup (canceling coroutines, closing streams, releasing listeners).
     */
    fun register(registrar: FeatureRegistrar): FeatureTeardown = FeatureTeardown.NOOP
}

interface PodFeatureFactory {
    val id: ClarpModule
    fun create(): PodFeature
}

fun interface FeatureTeardown {
    fun teardown()
    companion object {
        val NOOP = FeatureTeardown {}
    }
}
```

Gradle dependency graph (acyclic):

```
:core  <──  :feature-api  <──  :feature-org
               ▲           └── :feature-updates
               │           └── :feature-<name>
               │
             :app  (Composition Root ONLY: depends on :core, :feature-api, and :feature-*)
```

---

## 5. Boot Composition Root Rule

Every platform has **exactly one** Boot Composition Root:

- **Host:** `server-rs/crates/clarp-host/src/bootstrap.rs` (or `modules_registry.rs`)
- **Desktop:** `desktop-rs/slint-app/src/composition.rs`
- **iOS:** `ClarpNative/App/FeatureCompositionRoot.swift`
- **Android:** `app/src/main/kotlin/com/maxteabag/clarp/FeatureCompositionRoot.kt`

The Composition Root is the **only** file in the codebase allowed to reference concrete optional feature factories (`OrgFeatureFactory`, `UpdatesFeatureFactory`, etc.). Core modules (`:core`, `:feature-api`, `Chats`, `NavRail`/`TabBar`, `AppModel`/`HostModel`, `edge.rs`) must **never** import or name concrete optional feature implementations.

At boot:
1. Load persisted local enabled set (`ClientFeaturePreferences` / `Settings` / `config.toml`).
2. Read the connected Host(s) `/server-info` manifest (if available).
3. Compute `active = resolveActiveModules(localEnabled, hostManifests)`.
4. Call `registry.reconcile(active)`.

---

## 6. Dynamic Toggle & Reconciliation Rule

When a user switches `Feature preset` (`Minimal` ↔ `Standard` ↔ `Full`), toggles an individual module in Settings, or connects/disconnects a Host with a different `/server-info` manifest, the Composition Root calls `registry.reconcile(nextActive)`:

1. **Compute diff:**
   - `toDisable = currentActive - nextActive` (never contains core modules)
   - `toEnable = nextActive - currentActive`
2. **Teardown disabled features first** (in reverse registration order):
   - Invoke each feature's `FeatureTeardown.teardown()` (canceling coroutines/tasks, timers, observers).
   - Remove every `NavigationSlot`, `CommandSlot`, `SettingsSlot`, `ArtifactRendererSlot`, and `EventBusSlot` entry owned by that feature.
   - Drop the feature instance reference so its memory is reclaimed.
3. **Register newly enabled features** (in deterministic factory order):
   - Construct each feature via `factory.create()`.
   - Call `feature.register(scopedRegistrar)` and retain the teardown handle.
4. **Emit one atomic snapshot update** (`registry.snapshot` / `StateFlow` / `@Observable` / `VecModel`):
   - Navigation shell updates its visible tabs/rail/overflow items.
   - If the currently active navigation route no longer exists in `snapshot.navigationItems`, Core falls back to `chats`.
   - SSE client updates its active `subscribedSseEventTypes` filter.
   - Shared feed orchestrators re-evaluate `registry.hasDataRequirement(...)`.

**Invariants:**
- Calling `reconcile(sameSet)` is a strict no-op (zero teardowns, zero re-registrations).
- Toggling `minimal → standard → full → minimal` leaves zero active optional features, zero subscriptions, and zero leaked handles.
- Core modules (`chats`, `settings`, `core`) can never be torn down.

---

## 7. Zero-`if` Conformance Rule & Lint Gate

Core files must **never** branch on optional feature names.

### Prohibited Patterns in Core Files

- **Android (`app/.../ui/ChatsScreen.kt`, `ClarpApp.kt`, `PhoneSettingsPages.kt`, `model/HostSseDispatch.kt`, `model/HostModel.kt`):**
  - `moduleEnabled(ClarpModule.<OPTIONAL>)`
  - `ModuleResolver.isEnabled(ClarpModule.<OPTIONAL>`
- **iOS (`ClarpNative/Views/ContentView.swift`, `ClarpNative/Stores/AppModel.swift`, `MenuBarView.swift`):**
  - `moduleEnabled(.<optional>)`
  - `ModuleResolver.isEnabled(.<optional>`
- **Desktop (`desktop-rs/slint-app/src/nav.rs`, `desktop-rs/core/src/model.rs`):**
  - `module_enabled(..., ClarpModule::<Optional>)`
- **Host (`server-rs/crates/clarp-host/src/edge.rs`):**
  - `modules.is_enabled(Module::<Optional>)`

*(Allowed locations: the single `FeatureCompositionRoot` / `bootstrap.rs`, the `FeaturesSettingsPage` toggle UI itself, and unit tests.)*

### Grep-Verifiable Lint Gate

CI and local pre-merge checks can verify zero regressions with a single `rg` check per platform:

```sh
# Example (Android core UI files):
rg -n 'moduleEnabled\s*\(\s*ClarpModule\.(ORGANIZATION|UPDATES|INTENTIONS|DASHBOARDS|TEAMS|STORIES|GOALS|JANITORS|PODCASTS|CALLS|MEETINGS|ORACLE|VOICE|CAR_MODE|WATCH|FLIC)' \
  app/src/main/kotlin/com/maxteabag/clarp/ClarpApp.kt \
  app/src/main/kotlin/com/maxteabag/clarp/ui/ChatsScreen.kt \
  app/src/main/kotlin/com/maxteabag/clarp/ui/PhoneSettingsPages.kt
# Expected: exit code 1 (0 matches)
```

As each platform migrates optional features onto `PodFeatureRegistry`, its core files are added to the zero-match lint gate so `if (moduleEnabled(...))` checks can never creep back in.

---

## 8. Cross-Platform Adoption Waves

| Wave | Platform | Deliverable |
| --- | --- | --- |
| **Wave 1** | Spec + Android | Canonical `pod-feature-contract.md`; Android `:feature-api` + standalone `:feature-org` and `:feature-updates` modules + `PodFeatureRegistry` wiring in `:app` |
| **Wave 2** | Host, Desktop, iOS | Implement `HostFeatureModule` registry in `server-rs`, `PodFeature` registry in `desktop-rs/core`, and `PodFeature` protocol + `FeatureCompositionRoot` in `clarp-ios` |
| **Wave 3+** | All 4 platforms | Extract remaining optional features (`intentions`, `dashboards`, `teams`, `stories`, `goals`, `podcasts`, `voice`/`calls`/`meetings`/`oracle`, `watch`/`flic`) into standalone feature modules and enforce the zero-`if` lint gate across all core files |
