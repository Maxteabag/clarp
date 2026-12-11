//! Runtime registry managing active [`PodDesktopFeature`] registrations,
//! dynamic reconciliation, and slot queries.

use std::collections::{HashMap, HashSet};

use crate::modules::{ClarpModule, HostModuleManifest};
use crate::settings::Settings;

use super::{
    CommandSpec, FeatureDataRequirement, FeatureDescriptor, FeatureRegistrar, FeatureTeardown,
    NavPlacement, NavRailItemSpec, PodDesktopFeature, ReconcileDelta, SettingsSectionSpec, catalog,
    resolve_enabled_modules,
};

struct ActiveEntry {
    module: ClarpModule,
    teardown: Box<dyn FeatureTeardown>,
    registrar: FeatureRegistrar,
}

/// Owns the desktop feature catalog, reconciles active features against local
/// preferences and Host manifests, and exposes sorted slot snapshots.
pub struct DesktopFeatureRegistry {
    features: Vec<Box<dyn PodDesktopFeature>>,
    descriptors: HashMap<ClarpModule, FeatureDescriptor>,
    /// All optional command IDs known to the catalog mapped to their owning module.
    command_owners: HashMap<&'static str, ClarpModule>,
    /// All optional settings section keys mapped to their owning module.
    section_owners: HashMap<&'static str, ClarpModule>,
    /// All SSE event kinds claimed by catalog features (an event kind may be
    /// subscribed by multiple features, e.g. `"artifact-updated"`).
    sse_event_owners: HashMap<&'static str, Vec<ClarpModule>>,
    /// Modules using cross-Host support resolution (e.g. Updates, Stories).
    cross_host_modules: HashSet<ClarpModule>,
    /// Currently active feature registrations in registration order.
    active_entries: Vec<ActiveEntry>,
    active_set: HashSet<ClarpModule>,
    // Materialized slot snapshots rebuilt atomically on each change.
    nav_items: Vec<NavRailItemSpec>,
    commands: Vec<CommandSpec>,
    settings_sections: Vec<SettingsSectionSpec>,
    sse_event_kinds: HashSet<&'static str>,
    artifact_kinds: HashSet<&'static str>,
    data_requirements: HashSet<FeatureDataRequirement>,
}

impl DesktopFeatureRegistry {
    /// Creates a registry from an explicit feature catalog, activating core
    /// features immediately.
    pub fn new(features: Vec<Box<dyn PodDesktopFeature>>) -> Self {
        let mut descriptors = HashMap::with_capacity(features.len());
        let mut command_owners = HashMap::new();
        let mut section_owners = HashMap::new();
        let mut sse_event_owners: HashMap<&'static str, Vec<ClarpModule>> = HashMap::new();
        let mut cross_host_modules = HashSet::new();

        for feat in &features {
            let desc = feat.descriptor();
            let id = desc.id;
            if desc.cross_host_enabled {
                cross_host_modules.insert(id);
            }
            for cmd in &desc.commands {
                command_owners.insert(cmd.id, id);
            }
            if let Some(sec) = &desc.settings_section {
                section_owners.insert(sec.section_key, id);
            }
            for &kind in desc.sse_event_kinds {
                sse_event_owners.entry(kind).or_default().push(id);
            }
            descriptors.insert(id, desc);
        }

        let mut registry = Self {
            features,
            descriptors,
            command_owners,
            section_owners,
            sse_event_owners,
            cross_host_modules,
            active_entries: Vec::new(),
            active_set: HashSet::new(),
            nav_items: Vec::new(),
            commands: Vec::new(),
            settings_sections: Vec::new(),
            sse_event_kinds: HashSet::new(),
            artifact_kinds: HashSet::new(),
            data_requirements: HashSet::new(),
        };

        let core_only: HashSet<ClarpModule> = ClarpModule::CORE.iter().copied().collect();
        registry.reconcile(&core_only);
        registry
    }

    /// Creates a registry from the canonical Desktop boot catalog (`features::catalog()`).
    pub fn from_catalog() -> Self {
        Self::new(catalog())
    }

    /// Reconciles active features to match `enabled_modules` (core modules are
    /// always retained and can never be torn down).
    ///
    /// Invariants:
    /// - Reconciling with the same effective set is a strict no-op (zero
    ///   teardowns and zero re-registrations).
    /// - Newly disabled features are torn down first, in reverse registration
    ///   order.
    /// - Newly enabled features are registered in deterministic catalog order.
    pub fn reconcile(&mut self, enabled_modules: &HashSet<ClarpModule>) -> ReconcileDelta {
        let mut next_active = HashSet::new();
        for feat in &self.features {
            let id = feat.id();
            if feat.is_core() || id.is_core() || enabled_modules.contains(&id) {
                next_active.insert(id);
            }
        }

        if next_active == self.active_set {
            return ReconcileDelta::default();
        }

        let mut delta = ReconcileDelta::default();

        // 1. Teardown disabled features in reverse registration order.
        let mut kept = Vec::with_capacity(self.active_entries.len());
        let mut to_teardown = Vec::new();
        for entry in self.active_entries.drain(..) {
            if next_active.contains(&entry.module) {
                kept.push(entry);
            } else {
                to_teardown.push(entry);
            }
        }
        self.active_entries = kept;
        for entry in to_teardown.into_iter().rev() {
            delta.disabled.push(entry.module);
            entry.teardown.teardown();
        }

        // 2. Register newly enabled features in deterministic catalog order.
        for feat in &self.features {
            let id = feat.id();
            if next_active.contains(&id) && !self.active_set.contains(&id) {
                let mut reg = FeatureRegistrar::default();
                let teardown = feat.register(&mut reg);
                self.active_entries.push(ActiveEntry {
                    module: id,
                    teardown,
                    registrar: reg,
                });
                delta.enabled.push(id);
            }
        }

        self.active_set = next_active;
        self.rebuild_snapshot();
        delta
    }

    /// Resolves enabled modules from `settings` and connected Host manifests
    /// and reconciles the registry in one step.
    pub fn reconcile_for_settings(
        &mut self,
        settings: &Settings,
        primary_host: Option<&HostModuleManifest>,
        all_hosts: &[&HostModuleManifest],
    ) -> ReconcileDelta {
        let enabled = resolve_enabled_modules(
            settings,
            primary_host,
            all_hosts,
            &self.cross_host_modules,
        );
        self.reconcile(&enabled)
    }

    fn rebuild_snapshot(&mut self) {
        self.nav_items.clear();
        self.commands.clear();
        self.settings_sections.clear();
        self.sse_event_kinds.clear();
        self.artifact_kinds.clear();
        self.data_requirements.clear();

        for entry in &self.active_entries {
            self.nav_items.extend(entry.registrar.nav_items.iter().cloned());
            self.commands.extend(entry.registrar.commands.iter().cloned());
            self.settings_sections
                .extend(entry.registrar.settings_sections.iter().cloned());
            self.sse_event_kinds
                .extend(entry.registrar.sse_event_kinds.iter().copied());
            self.artifact_kinds
                .extend(entry.registrar.artifact_kinds.iter().copied());
            self.data_requirements
                .extend(entry.registrar.data_requirements.iter().copied());
        }

        self.nav_items
            .sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(b.id)));
        self.settings_sections
            .sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(b.id)));
    }

    /// Active canonical modules after the latest reconciliation.
    pub fn active_modules(&self) -> &HashSet<ClarpModule> {
        &self.active_set
    }

    /// Number of currently active features.
    pub fn active_count(&self) -> usize {
        self.active_entries.len()
    }

    /// Whether `module` is currently active in the registry.
    pub fn is_feature_active(&self, module: ClarpModule) -> bool {
        self.active_set.contains(&module)
    }

    /// Every active navigation rail item sorted by `(order, id)`.
    pub fn active_nav_items(&self) -> &[NavRailItemSpec] {
        &self.nav_items
    }

    /// Active navigation rail items for a specific placement bucket.
    pub fn active_nav_items_for(&self, placement: NavPlacement) -> Vec<&NavRailItemSpec> {
        self.nav_items
            .iter()
            .filter(|item| item.placement == placement)
            .collect()
    }

    /// Active compact sidebar footer items (shown when the left rail is hidden).
    pub fn active_sidebar_footer_items(&self) -> Vec<&NavRailItemSpec> {
        self.nav_items
            .iter()
            .filter(|item| item.in_sidebar_footer)
            .collect()
    }

    /// Active items for the sidebar Workspace / More popover, ordered by
    /// `(workspace_menu_order, id)`.
    pub fn active_workspace_menu_items(&self) -> Vec<&NavRailItemSpec> {
        let mut items: Vec<&NavRailItemSpec> = self
            .nav_items
            .iter()
            .filter(|item| item.workspace_menu_order.is_some())
            .collect();
        items.sort_by(|a, b| {
            a.workspace_menu_order
                .cmp(&b.workspace_menu_order)
                .then_with(|| a.id.cmp(b.id))
        });
        items
    }

    /// Every active command registered by currently active features.
    pub fn active_commands(&self) -> &[CommandSpec] {
        &self.commands
    }

    /// Active commands flagged for display in the command palette.
    pub fn active_palette_commands(&self) -> Vec<&CommandSpec> {
        self.commands.iter().filter(|cmd| cmd.in_palette).collect()
    }

    /// Command IDs owned by currently inactive optional features.
    pub fn inactive_command_ids(&self) -> HashSet<&'static str> {
        self.command_owners
            .iter()
            .filter(|(_, module)| !self.active_set.contains(module))
            .map(|(&cmd_id, _)| cmd_id)
            .collect()
    }

    /// True if `action` is allowed to run (either not gated by an optional
    /// feature, or owned by a currently active feature).
    pub fn is_command_allowed(&self, action: &str) -> bool {
        match self.command_owners.get(action) {
            Some(owner) => self.active_set.contains(owner),
            None => true,
        }
    }

    /// Active Settings sections sorted by `(order, id)`.
    pub fn active_settings_sections(&self) -> &[SettingsSectionSpec] {
        &self.settings_sections
    }

    /// True if Settings section `section_key` is allowed to render (either not
    /// gated by an optional feature, or owned by a currently active feature).
    pub fn is_settings_section_allowed(&self, section_key: &str) -> bool {
        match self.section_owners.get(section_key) {
            Some(owner) => self.active_set.contains(owner),
            None => true,
        }
    }

    /// Union of Host event types subscribed by currently active features.
    pub fn active_sse_event_kinds(&self) -> &HashSet<&'static str> {
        &self.sse_event_kinds
    }

    /// True if an incoming SSE event of `event_kind` should be handled.
    ///
    /// Core/unregistered transport events (additive-only contract) always pass
    /// through; event kinds declared by catalog features are allowed only when
    /// at least one owning feature is currently active.
    pub fn is_sse_event_allowed(&self, event_kind: &str) -> bool {
        match self.sse_event_owners.get(event_kind) {
            Some(_) => self.sse_event_kinds.contains(event_kind),
            None => true,
        }
    }

    /// Union of artifact types handled by currently active features.
    pub fn active_artifact_kinds(&self) -> &HashSet<&'static str> {
        &self.artifact_kinds
    }

    /// True when at least one active feature declares `requirement`.
    pub fn has_data_requirement(&self, requirement: FeatureDataRequirement) -> bool {
        self.data_requirements.contains(&requirement)
    }

    /// True if `surface` is registered as an active navigation surface.
    pub fn is_surface_active(&self, surface: &str) -> bool {
        self.nav_items
            .iter()
            .any(|item| item.action.surface_name() == Some(surface))
    }

    /// If `current_surface` is no longer active after reconciliation, returns
    /// the core fallback surface (`"chats"`).
    pub fn fallback_surface(&self, current_surface: &str) -> Option<&'static str> {
        if current_surface.is_empty() || self.is_surface_active(current_surface) {
            None
        } else {
            Some("chats")
        }
    }

    /// Looks up the static descriptor for `module`.
    pub fn descriptor(&self, module: ClarpModule) -> Option<&FeatureDescriptor> {
        self.descriptors.get(&module)
    }

    /// Iterates over all descriptors registered in the boot catalog.
    pub fn descriptors(&self) -> impl Iterator<Item = &FeatureDescriptor> {
        self.descriptors.values()
    }
}
