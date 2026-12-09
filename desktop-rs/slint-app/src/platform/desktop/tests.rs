use super::*;
use serde_json::json;

#[test]
fn hyprland_xwayland_scale_uses_actual_monitor_scale_under_force_zero_scaling() {
    let monitors = json!([
        {"id": 0, "name": "eDP-1", "scale": 1.5, "focused": false},
        {"id": 1, "name": "DP-1", "scale": 1.0, "focused": true}
    ]);
    let clients_on_dp1 = json!([
        {"pid": 1001, "monitor": 1, "xwayland": true}
    ]);
    let clients_on_edp1 = json!([
        {"pid": 1001, "monitor": 0, "xwayland": true}
    ]);
    let native_wayland = json!([
        {"pid": 1001, "monitor": 1, "xwayland": false}
    ]);

    assert_eq!(resolve_hyprland_xwayland_scale(1001, true, &clients_on_dp1, &monitors), Some(1.0));
    assert_eq!(resolve_hyprland_xwayland_scale(1001, true, &clients_on_edp1, &monitors), Some(1.5));
    // When force_zero_scaling is off, Hyprland scales XWayland itself, so app stays 1.0.
    assert_eq!(resolve_hyprland_xwayland_scale(1001, false, &clients_on_edp1, &monitors), Some(1.0));
    // Native Wayland windows already get exact wp_fractional_scale_v1 from winit.
    assert_eq!(resolve_hyprland_xwayland_scale(1001, true, &native_wayland, &monitors), None);
    // Unmapped startup window falls back to the focused monitor's scale.
    assert_eq!(resolve_hyprland_xwayland_scale(9999, true, &clients_on_edp1, &monitors), Some(1.0));
}

#[test]
fn hyprland_force_zero_scaling_parses_bool_and_int_formats() {
    assert!(parse_force_zero_scaling(&json!({"bool": true, "set": true})));
    assert!(!parse_force_zero_scaling(&json!({"bool": false, "set": true})));
    assert!(parse_force_zero_scaling(&json!({"int": 1, "set": true})));
    assert!(!parse_force_zero_scaling(&json!({"int": 0, "set": true})));
}
