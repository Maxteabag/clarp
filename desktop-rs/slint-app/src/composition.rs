//! Single Desktop Boot Composition Root.
//!
//! Instantiates `DesktopFeatureRegistry` from `clarp_core::features::catalog()`,
//! reconciles active features against local preferences and connected Host
//! `/server-info` manifests, projects the active navigation items into
//! `NavBridge`, and retreats from any surface that was dynamically disabled.

use clarp_core::features::{DesktopFeatureRegistry, NavPlacement, NavRailItemSpec};
use slint::ComponentHandle;

use crate::{App, AppWindow, NavBridge, RailItem};

/// Constructs the Desktop feature registry from the canonical boot catalog.
pub fn new_registry() -> DesktopFeatureRegistry {
    DesktopFeatureRegistry::from_catalog()
}

fn to_rail_item(spec: &NavRailItemSpec, for_sidebar: bool) -> RailItem {
    let tip = if for_sidebar {
        crate::catalogue::local(spec.sidebar_label)
    } else {
        crate::catalogue::local(spec.label)
    };
    let accessible_id = if for_sidebar {
        spec.sidebar_accessible_id
    } else {
        spec.accessible_id
    };
    RailItem {
        id: spec.id.into(),
        action: spec.action.target().into(),
        action_kind: spec.action.kind_str().into(),
        icon_key: spec.icon.into(),
        tip: tip.into(),
        accessible_id: accessible_id.into(),
        badge_kind: spec.badge.map_or("", |b| b.as_str()).into(),
        badge: 0,
        selected: false,
    }
}

/// Projects the registry's active navigation items into `NavBridge` for both
/// the left `NavRail` and the compact `Sidebar` footer.
pub fn sync_nav_models(registry: &DesktopFeatureRegistry, window: &AppWindow) {
    let bridge = window.global::<NavBridge>();
    window.global::<crate::VoiceBridge>().set_input_enabled(registry.is_command_allowed("talk"));
    window.global::<crate::HostDownBridge>().set_invite_enabled(registry.is_command_allowed("organization"));

    let primary: Vec<RailItem> = registry
        .active_nav_items_for(NavPlacement::Primary)
        .into_iter()
        .map(|spec| to_rail_item(spec, false))
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_primary_items(), primary, |m| {
        bridge.set_primary_items(m)
    });

    let footer: Vec<RailItem> = registry
        .active_nav_items_for(NavPlacement::Footer)
        .into_iter()
        .map(|spec| to_rail_item(spec, false))
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_footer_items(), footer, |m| {
        bridge.set_footer_items(m)
    });

    let sidebar_footer: Vec<RailItem> = registry
        .active_sidebar_footer_items()
        .into_iter()
        .map(|spec| to_rail_item(spec, true))
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_sidebar_footer_items(), sidebar_footer, |m| {
        bridge.set_sidebar_footer_items(m)
    });

    let workspace_menu: Vec<RailItem> = registry
        .active_workspace_menu_items()
        .into_iter()
        .map(|spec| to_rail_item(spec, true))
        .collect();
    crate::model_sync::sync_model_rc(&bridge.get_workspace_menu_items(), workspace_menu, |m| {
        bridge.set_workspace_menu_items(m)
    });
}

/// Reconciles `app.features` against the engine's current settings and Host
/// manifests, projects active navigation models into `NavBridge`, and retreats
/// to `"chats"` if the currently visible surface was disabled.
pub fn reconcile(app: &App, window: &AppWindow) {
    {
        let engine = app.engine.borrow();
        let all_hosts = engine.all_host_modules();
        let mut registry = app.features.borrow_mut();
        registry.reconcile_for_settings(
            engine.settings(),
            Some(engine.host_modules()),
            &all_hosts,
        );
    }

    let fallback = {
        let registry = app.features.borrow();
        sync_nav_models(&registry, window);
        let surface = window.get_surface();
        registry.fallback_surface(surface.as_str())
    };

    if let Some(target) = fallback {
        window.set_surface(target.into());
        crate::updates_view::clear_if_hidden(window);
        crate::artifacts_library_view::clear_if_hidden(window);
        crate::teams_view::clear_if_hidden(window);
        crate::intentions_view::clear_if_hidden(window);
        crate::dashboards_view::clear_if_hidden(window);
        crate::org_view::clear_if_hidden(window);
    }
}
