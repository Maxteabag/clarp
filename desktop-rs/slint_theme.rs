//! Shared adapter between generated Slint globals and the verified Rust catalog.
//! The desktop and the component lab have separate Slint entry points. Each
//! compiles this adapter against its own generated Palette and Design types.

pub(crate) fn apply(palette: &crate::Palette<'_>, design: &crate::Design<'_>, id: &str) {
    let g = clarp_core::reading_theme::grammar(id);
    design.set_material(g.material.token().into());
    design.set_rhythm(g.rhythm.token().into());
    design.set_stream(g.stream.token().into());
    design.set_chrome(g.chrome.token().into());
    design.set_weight(g.weight.into());
    design.set_tracking(g.tracking as f32);
    design.set_stroke(g.stroke.into());
    design.set_inset(g.inset.into());
    design.set_inner(g.inner.into());
    design.set_duration_ms(g.duration.into());
    design.set_damping(g.damping as f32);
    design.set_ratio(g.ratio as f32);
    design.set_leading(g.leading as f32);
    design.set_ui_leading(g.ui_leading as f32);
    design.set_target(g.target.into());
    let paint = clarp_core::reading_theme::paint(id);
    let tint = |[a, r, g, b]: [u8; 4]| slint::Color::from_argb_u8(a, r, g, b);
    palette.set_window(tint(paint.window));
    palette.set_raised(tint(paint.raised));
    palette.set_sunken(tint(paint.sunken));
    palette.set_control(tint(paint.control));
    palette.set_hover(tint(paint.hover));
    palette.set_border(tint(paint.border));
    palette.set_rule(tint(paint.rule));
    palette.set_text(tint(paint.text));
    palette.set_chrome_text(tint(paint.chrome_text));
    palette.set_muted(tint(paint.muted));
    palette.set_faint(tint(paint.faint));
    palette.set_accent(tint(paint.accent));
    palette.set_focus(tint(paint.focus));
    palette.set_accent_text(tint(paint.accent_text));
    palette.set_bubble(tint(paint.bubble));
    palette.set_success(tint(paint.success));
    palette.set_warning(tint(paint.warning));
    palette.set_danger(tint(paint.danger));
    palette.set_danger_surface(tint(paint.danger_surface));
    palette.set_link(tint(paint.link));
    palette.set_selection(tint(paint.selection));
    palette.set_selected_text(tint(paint.selected_text));
    palette.set_shadow(tint(paint.shadow));
    palette.set_scrim(tint(paint.scrim));
}
