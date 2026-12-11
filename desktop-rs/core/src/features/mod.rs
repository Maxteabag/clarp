//! Pod Desktop feature module contract, boot catalog, and dynamic registry.
//!
//! Core UI shells (navigation rail, sidebar footer, command palette, settings
//! visibility) read active contributions from [`DesktopFeatureRegistry`]
//! instead of branching on scattered `module_enabled(...)` checks.

pub mod catalog;
pub mod registry;

use std::collections::HashSet;

use crate::modules::{self, ClarpModule, HostModuleManifest};
use crate::settings::Settings;

pub use catalog::catalog;
pub use registry::DesktopFeatureRegistry;

/// Placement bucket inside the desktop navigation rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavPlacement {
    /// Main top rail group (Chats, Search, Artifacts, Updates, Intentions, Dashboards, Teams, Organization).
    Primary,
    /// Bottom utility rail group (Voice mute, Interaction mode, Settings).
    Footer,
}

impl NavPlacement {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Footer => "footer",
        }
    }
}

/// Action triggered when a navigation rail item is activated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavRailAction {
    /// Selects a top-level surface (`"chats"`, `"updates"`, `"teams"`, `"settings"`, ...).
    Surface(&'static str),
    /// Dispatches a named command (`"search-messages"`, `"toggle-artifacts"`, `"mute"`, `"toggle-interaction-mode"`).
    Command(&'static str),
}

impl NavRailAction {
    pub const fn kind_str(self) -> &'static str {
        match self {
            Self::Surface(_) => "surface",
            Self::Command(_) => "command",
        }
    }

    pub const fn target(self) -> &'static str {
        match self {
            Self::Surface(name) | Self::Command(name) => name,
        }
    }

    pub const fn surface_name(self) -> Option<&'static str> {
        match self {
            Self::Surface(name) => Some(name),
            Self::Command(_) => None,
        }
    }
}

/// Reactive badge feed bound to a navigation rail item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavBadgeKind {
    Artifacts,
    Attention,
    IntentionsAttention,
}

impl NavBadgeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Artifacts => "artifacts",
            Self::Attention => "attention",
            Self::IntentionsAttention => "intentions",
        }
    }
}

/// Declarative specification for one item in the Desktop NavRail (and
/// optionally the compact sidebar footer when the left rail is hidden).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavRailItemSpec {
    /// Stable unique item identifier (e.g. `"nav.updates"`).
    pub id: &'static str,
    /// Canonical module that owns this navigation item.
    pub feature: ClarpModule,
    /// Primary (top) or Footer (bottom) rail placement.
    pub placement: NavPlacement,
    /// Deterministic sort key within its placement bucket.
    pub order: i32,
    /// Vector icon key resolved by the Slint UI (`"chats"`, `"updates"`, ...).
    pub icon: &'static str,
    /// English tooltip / accessibility label key (translated at render time).
    pub label: &'static str,
    /// Optional explicit accessibility ID on the NavRail button.
    pub accessible_id: &'static str,
    /// Surface switch or command action triggered on activation.
    pub action: NavRailAction,
    /// Optional reactive badge count source.
    pub badge: Option<NavBadgeKind>,
    /// Optional primary keyboard shortcut label (e.g. `"Ctrl+2"`).
    pub shortcut: Option<&'static str>,
    /// Whether this item also appears in the compact sidebar footer when the
    /// left navigation rail is hidden in Standard mode.
    pub in_sidebar_footer: bool,
    /// Label shown in the compact sidebar footer tooltip (falls back to `label`).
    pub sidebar_label: &'static str,
    /// Explicit accessibility ID in the compact sidebar footer (e.g. `"sidebar-updates"`).
    pub sidebar_accessible_id: &'static str,
    /// Optional sort key for the sidebar Workspace/More popover when the left
    /// navigation rail is hidden in Standard mode (`None` omits it from the popover).
    pub workspace_menu_order: Option<i32>,
}

/// Declarative command contribution owned by a feature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// Action ID dispatched by `commands::run` (e.g. `"updates"`, `"talk"`).
    pub id: &'static str,
    /// Owning canonical module.
    pub feature: ClarpModule,
    /// Default keyboard shortcut chord, if any.
    pub shortcut: Option<&'static str>,
    /// Whether the command is listed in the Ctrl+K command palette.
    pub in_palette: bool,
}

/// Declarative Settings section contribution owned by a feature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsSectionSpec {
    /// Stable unique section registration ID (e.g. `"settings.voice"`).
    pub id: &'static str,
    /// Owning canonical module.
    pub feature: ClarpModule,
    /// Canonical section heading key in `catalogue::SECTIONS` (e.g. `"VOICE & AUDIO"`).
    pub section_key: &'static str,
    /// Settings category bucket (`"chats"`, `"audio"`, `"host"`, ...).
    pub category: &'static str,
    /// Sort order within its category.
    pub order: i32,
}

/// Shared Host data feeds requested by active features.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FeatureDataRequirement {
    ArtifactsFeed,
    TranscriptionCapabilities,
    VoicePlayback,
}

/// Complete declarative descriptor for a Desktop feature module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureDescriptor {
    /// Canonical module identifier.
    pub id: ClarpModule,
    /// True for always-on core modules (`Chats`, `Settings`, `Core`).
    pub is_core: bool,
    /// Primary navigation rail contribution, if any.
    pub nav_item: Option<NavRailItemSpec>,
    /// Additional navigation rail contributions (used by `Core` for Search,
    /// Artifacts, and the interaction-mode toggle).
    pub extra_nav_items: Vec<NavRailItemSpec>,
    /// Command actions owned by this feature.
    pub commands: Vec<CommandSpec>,
    /// Optional Settings section owned by this feature.
    pub settings_section: Option<SettingsSectionSpec>,
    /// Host event type names consumed by this feature.
    pub sse_event_kinds: &'static [&'static str],
    /// Artifact type names rendered or handled by this feature.
    pub artifact_kinds: &'static [&'static str],
    /// Shared data feeds required while this feature is active.
    pub data_requirements: &'static [FeatureDataRequirement],
    /// When true, multi-Host resolution enables this feature if any connected
    /// Host supports it (e.g. Updates, Stories).
    pub cross_host_enabled: bool,
}

impl FeatureDescriptor {
    /// Iterates over every navigation item declared by this descriptor.
    pub fn all_nav_items(&self) -> impl Iterator<Item = &NavRailItemSpec> {
        self.nav_item.iter().chain(self.extra_nav_items.iter())
    }
}

/// Teardown handle returned by [`PodDesktopFeature::register`] and invoked
/// when a feature is dynamically toggled off during reconciliation.
pub trait FeatureTeardown: Send + Sync {
    fn teardown(self: Box<Self>);
}

/// Default no-op teardown handle for purely declarative features.
pub struct NoopTeardown;

impl FeatureTeardown for NoopTeardown {
    fn teardown(self: Box<Self>) {}
}

/// Scoped registrar passed to [`PodDesktopFeature::register`].
#[derive(Debug, Default)]
pub struct FeatureRegistrar {
    pub(crate) nav_items: Vec<NavRailItemSpec>,
    pub(crate) commands: Vec<CommandSpec>,
    pub(crate) settings_sections: Vec<SettingsSectionSpec>,
    pub(crate) sse_event_kinds: Vec<&'static str>,
    pub(crate) artifact_kinds: Vec<&'static str>,
    pub(crate) data_requirements: Vec<FeatureDataRequirement>,
}

impl FeatureRegistrar {
    pub fn register_nav_item(&mut self, item: NavRailItemSpec) {
        self.nav_items.push(item);
    }

    pub fn register_command(&mut self, command: CommandSpec) {
        self.commands.push(command);
    }

    pub fn register_settings_section(&mut self, section: SettingsSectionSpec) {
        self.settings_sections.push(section);
    }

    pub fn subscribe_sse_events(&mut self, kinds: &'static [&'static str]) {
        self.sse_event_kinds.extend_from_slice(kinds);
    }

    pub fn register_artifact_kinds(&mut self, kinds: &'static [&'static str]) {
        self.artifact_kinds.extend_from_slice(kinds);
    }

    pub fn require_data(&mut self, requirements: &'static [FeatureDataRequirement]) {
        self.data_requirements.extend_from_slice(requirements);
    }

    /// Registers every contribution declared on `descriptor`.
    pub fn register_descriptor(&mut self, descriptor: &FeatureDescriptor) {
        for item in descriptor.all_nav_items() {
            self.register_nav_item(item.clone());
        }
        for cmd in &descriptor.commands {
            self.register_command(cmd.clone());
        }
        if let Some(section) = &descriptor.settings_section {
            self.register_settings_section(section.clone());
        }
        self.subscribe_sse_events(descriptor.sse_event_kinds);
        self.register_artifact_kinds(descriptor.artifact_kinds);
        self.require_data(descriptor.data_requirements);
    }
}

/// Desktop feature contract implemented by every core and optional feature in
/// the Desktop boot composition catalog.
pub trait PodDesktopFeature: Send + Sync {
    /// Canonical module identifier.
    fn id(&self) -> ClarpModule;

    /// Declarative metadata describing this feature's slot contributions.
    fn descriptor(&self) -> FeatureDescriptor;

    /// Always-on core modules cannot be disabled during reconciliation.
    fn is_core(&self) -> bool {
        self.id().is_core()
    }

    /// Registers this feature's slot contributions into `reg` and returns a
    /// teardown handle invoked when the feature becomes inactive.
    fn register(&self, reg: &mut FeatureRegistrar) -> Box<dyn FeatureTeardown> {
        let desc = self.descriptor();
        reg.register_descriptor(&desc);
        Box::new(NoopTeardown)
    }
}

/// Summary of changes produced by [`DesktopFeatureRegistry::reconcile`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReconcileDelta {
    /// Modules newly activated during this reconciliation pass.
    pub enabled: Vec<ClarpModule>,
    /// Modules deactivated and torn down during this reconciliation pass.
    pub disabled: Vec<ClarpModule>,
}

impl ReconcileDelta {
    pub fn changed(&self) -> bool {
        !self.enabled.is_empty() || !self.disabled.is_empty()
    }
}

/// Computes the effective enabled module set for the Desktop client by
/// intersecting local settings with the primary Host's `/server-info` manifest
/// (and all connected Hosts for cross-Host features such as Updates/Stories).
pub fn resolve_enabled_modules(
    settings: &Settings,
    primary_host: Option<&HostModuleManifest>,
    all_hosts: &[&HostModuleManifest],
    cross_host_modules: &HashSet<ClarpModule>,
) -> HashSet<ClarpModule> {
    let mut enabled = HashSet::new();
    for &module in ClarpModule::ALL {
        let active = if cross_host_modules.contains(&module) && !all_hosts.is_empty() {
            modules::module_enabled_any_host(settings, all_hosts, module)
        } else {
            modules::module_enabled(settings, primary_host, module)
        };
        if active {
            enabled.insert(module);
        }
    }
    enabled
}
