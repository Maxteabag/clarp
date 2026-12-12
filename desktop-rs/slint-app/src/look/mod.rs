//! Every preference (`clarp_core::prefs`) applied to the window: the `Look`
//! global (typography and layout), the palette's colour overrides and font
//! size, the bars, the clock, folds and behaviour. Also what the `pref:`
//! actions do (Ctrl+K, Settings, `:set`), the value editor and colour
//! picker, export and import, editing the settings file and reloading it
//! when it changes on disk.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use clarp_core::prefs::{self, Kind, Spec};
use clarp_engine::Change;
use serde_json::Value;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{App, AppWindow, Look, Palette, PrefEditor, Swatch};
use clarp_core::tr;

// i18n-screen: settings

pub const EDITOR: &str = "pref-editor";
pub const CONFIRM: &str = "pref-confirm";

/// What the value editor is editing, and the value to put back on Escape.
#[derive(Debug, Clone)]
struct Editing {
    /// A setting's name, or "import" for the import path.
    name: String,
    theme: String,
    before: Option<Value>,
}

type ConfirmCallback = Box<dyn FnOnce(&Rc<App>, &AppWindow)>;

thread_local! {
    static EDITING: RefCell<Option<Editing>> = const { RefCell::new(None) };
    /// What changes a row's height, as last applied: when it changes, the
    /// chat measures its rows again.
    static SHAPE: RefCell<String> = const { RefCell::new(String::new()) };
    /// The settings file's last change seen (its mtime and length).
    pub(super) static SEEN: RefCell<Option<(std::time::SystemTime, u64)>> = const { RefCell::new(None) };
    pub(super) static WATCH: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
    /// The settings file's problems, and the last export/import result.
    pub(super) static NOTICES: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    /// An action the confirmation is for, and whether it was confirmed.
    pub(super) static CONFIRMING: RefCell<String> = const { RefCell::new(String::new()) };
    pub(super) static CONFIRMING_CB: RefCell<Option<ConfirmCallback>> = const { RefCell::new(None) };
    pub(super) static CONFIRMED: Cell<bool> = const { Cell::new(false) };
    /// The settings file could not be read the last time it changed.
    static BROKEN: Cell<bool> = const { Cell::new(false) };
    /// The interface scale last applied.
    static SCALE: Cell<f32> = const { Cell::new(0.0) };
    /// Clears the zoom's "120%" a moment after the last change.
    static ZOOM_NOTE: RefCell<Option<slint::Timer>> = const { RefCell::new(None) };
}

/// The settings file's problems and the last export or import, for the
/// Settings view.
pub fn notices() -> Vec<String> {
    NOTICES.with(|n| n.borrow().clone())
}

fn notice(lines: Vec<String>) {
    for line in &lines {
        eprintln!("clarp-slint: settings: {line}");
    }
    NOTICES.with(|n| *n.borrow_mut() = lines);
}

fn text_of(settings: &clarp_core::settings::Settings, name: &str) -> String {
    prefs::find(name).map(|spec| prefs::current(settings, spec, &prefs::theme_of(settings))).and_then(|v| v.as_str().map(str::to_owned)).unwrap_or_default()
}

/// The theme's colours with the user's overrides, and the font size, over
/// what `view::apply_theme` just set (it calls this).
pub fn over_theme(window: &AppWindow, theme: &str) {
    let Some(app) = crate::app() else { return };
    let Ok(engine) = app.engine.try_borrow() else { return };
    let settings = engine.settings();
    let palette = window.global::<Palette>();
    // A foreign settings edit must never replace Studio's verified colours
    // with a palette the editor itself would have rejected.
    if theme == clarp_core::reading_theme::CUSTOM_ID
        && let Some(overrides) = settings.get(prefs::COLOR_OVERRIDES_KEY).and_then(|v| v.get(theme))
        && !overrides.is_null()
        && let Err(e) = beauty_compiler::validate(prefs::themed(settings, theme))
    {
        notice(vec![e]);
        return;
    }
    for spec in prefs::specs() {
        let Kind::Color { role } = spec.kind else { continue };
        let Some(color) = prefs::stored(settings, spec, theme).and_then(|v| prefs::validate(spec, &v).ok()).and_then(|v| v.as_str().and_then(crate::view::color)) else {
            continue;
        };
        match role {
            "window" => palette.set_window(color),
            "raised" => palette.set_raised(color),
            "sunken" => palette.set_sunken(color),
            "control" => palette.set_control(color),
            "hover" => palette.set_hover(color),
            "border" => palette.set_border(color),
            "rule" => palette.set_rule(color),
            "text" => palette.set_text(color),
            "chromeText" => palette.set_chrome_text(color),
            "mutedText" => palette.set_muted(color),
            "faintText" => palette.set_faint(color),
            "accent" => palette.set_accent(color),
            "focus" => palette.set_focus(color),
            "accentText" => palette.set_accent_text(color),
            "bubble" => palette.set_bubble(color),
            "success" => palette.set_success(color),
            "warning" => palette.set_warning(color),
            "danger" => palette.set_danger(color),
            "dangerSurface" => palette.set_danger_surface(color),
            "link" => palette.set_link(color),
            other => eprintln!("clarp-slint: no palette colour {other}"),
        }
    }
    // A focus colour of its own only when chosen; else the accent override
    // carries it, as the theme's accent does.
    let focus = prefs::find("color.focus").and_then(|s| prefs::stored(settings, s, theme));
    if focus.is_none()
        && reading_has_no_focus(theme)
        && let Some(accent) = prefs::find("color.accent").and_then(|s| prefs::stored(settings, s, theme)).and_then(|v| v.as_str().and_then(crate::view::color))
    {
        palette.set_focus(accent);
    }
    // The font size is the font picker's override (apply_theme reads it);
    // a code font of one's own replaces the one the theme's font gives.
    if let Some(code) = prefs::find("codefont").and_then(|s| prefs::stored(settings, s, theme)).and_then(|v| v.as_str().map(str::to_owned)).filter(|c| !c.trim().is_empty()) {
        palette.set_code_family(code.trim().into());
    }
}

fn reading_has_no_focus(theme: &str) -> bool {
    clarp_core::reading_theme::theme(theme).get("focus").is_none()
}

struct ShapeInputs<'a> {
    code_size: f32,
    paragraph_spacing: f32,
    heading_scale: f32,
    measure: f32,
    bubble_width: f32,
    message_spacing: f32,
    code_font: &'a str,
    font_weight: &'a str,
    body_size: f32,
    body_family: &'a str,
}

fn format_shape_key(s: &ShapeInputs<'_>) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(96);
    let _ = write!(
        out,
        "{}/{}/{}/{}/{}/{}/{}/{}/{}/{}",
        s.code_size,
        s.paragraph_spacing,
        s.heading_scale,
        s.measure,
        s.bubble_width,
        s.message_spacing,
        s.code_font,
        s.font_weight,
        s.body_size,
        s.body_family,
    );
    out
}

/// Applies every preference to the window, guarding Slint global property
/// writes with equality checks so redundant `Preferences` refreshes incur zero
/// reactive relayout invalidations when values did not change.
pub fn apply(app: &App, window: &AppWindow) {
    let Ok(engine) = app.engine.try_borrow() else {
        eprintln!("clarp-slint: settings: the engine is busy; applying later");
        return;
    };
    let settings = engine.settings();
    let n = |name: &str| prefs::number_of(settings, name) as f32;
    let flag = |name: &str| prefs::flag(settings, name);
    let choice = |name: &str| prefs::choice_of(settings, name);
    let look = window.global::<Look>();
    macro_rules! set_if {
        ($get:expr, $set:expr, $val:expr) => {{
            let val = $val;
            if $get != val {
                $set(val);
            }
        }};
    }
    let code_size = n("codesize");
    let paragraph_spacing = n("paragraphspacing");
    let heading_scale = n("headingscale");
    let raw_measure = n("measure");
    let bubble_width = n("bubblewidth");
    let message_spacing = if settings.get("layout/messageSpacing").is_some() { n("messagespacing") } else { n("messagespacing") * window.global::<crate::Design>().get_stream_spacing() };
    let font_weight = choice("fontweight");
    let code = text_of(settings, "codefont");
    let body = window.global::<Palette>().get_body_size();
    let family = window.global::<Palette>().get_body_family();
    let family_str = family.as_str();
    let advance = if family_str.contains("Mono") || family_str == "monospace" { 0.6 } else { 0.5 };
    let keyboard_focus = prefs::keyboard_focus(settings);
    let measure_px = if raw_measure > 0.0 {
        raw_measure * body * advance
    } else if settings.get("typography/measure").is_none() {
        clarp_core::reading_theme::effective(&prefs::theme_of(settings))["measure"].as_f64().unwrap() as f32
    } else {
        0.0
    };
    set_if!(look.get_unit(), |v| look.set_unit(v), n("chromesize") / 100.0);
    set_if!(look.get_code_scale(), |v| look.set_code_scale(v), code_size / 100.0);
    set_if!(look.get_paragraph_spacing(), |v| look.set_paragraph_spacing(v), paragraph_spacing);
    set_if!(look.get_heading_scale(), |v| look.set_heading_scale(v), heading_scale / 100.0);
    set_if!(look.get_measure(), |v| look.set_measure(v), measure_px);
    set_if!(look.get_weight(), |v| look.set_weight(v), font_weight.parse().unwrap_or(400));
    set_if!(
        look.get_density_pad(),
        |v| look.set_density_pad(v),
        match choice("density").as_str() {
            "compact" => -4.0,
            "spacious" => 5.0,
            _ => 0.0,
        }
    );
    set_if!(look.get_explorer_width(), |v| look.set_explorer_width(v), n("explorerwidth"));
    set_if!(look.get_bubble_share(), |v| look.set_bubble_share(v), bubble_width / 100.0);
    set_if!(look.get_message_spacing(), |v| look.set_message_spacing(v), message_spacing);
    set_if!(look.get_pane_gap(), |v| look.set_pane_gap(v), n("panegap"));
    set_if!(look.get_border_width(), |v| look.set_border_width(v), n("borderwidth"));
    set_if!(look.get_focus_border_width(), |v| look.set_focus_border_width(v), n("focusborderwidth"));
    set_if!(look.get_radius(), |v| look.set_radius(v), n("radius"));
    set_if!(look.get_scrollbar_width(), |v| look.set_scrollbar_width(v), n("scrollbarwidth"));
    let scrollbar = choice("scrollbar");
    if look.get_scrollbar().as_str() != scrollbar.as_str() {
        look.set_scrollbar(scrollbar.into());
    }
    set_if!(look.get_follow(), |v| look.set_follow(v), flag("follow"));
    set_if!(look.get_line_step(), |v| look.set_line_step(v), 40.0 * n("scrollspeed") / 100.0);
    set_if!(look.get_zoom(), |v| look.set_zoom(v), n("chatzoom") / 100.0);
    let shape = format_shape_key(&ShapeInputs {
        code_size,
        paragraph_spacing,
        heading_scale,
        measure: raw_measure,
        bubble_width,
        message_spacing,
        code_font: &code,
        font_weight: &font_weight,
        body_size: body,
        body_family: family_str,
    });
    let reshaped = SHAPE.with(|s| {
        let changed = *s.borrow() != shape;
        if changed {
            *s.borrow_mut() = shape;
        }
        changed
    });
    if reshaped {
        look.set_generation(look.get_generation().wrapping_add(1));
        app.chat_stash.borrow_mut().clear();
        app.compact_width_initialized.set(false);
    }
    set_if!(look.get_keyboard_focus(), |v| look.set_keyboard_focus(v), keyboard_focus);
    set_if!(
        look.get_show_attention_numbers(),
        |v| look.set_show_attention_numbers(v),
        prefs::show_attention_numbers(settings)
    );
    let theme_id = prefs::theme_of(settings);
    let chrome_family = crate::view::chrome_family(&theme_id, keyboard_focus);
    let palette = window.global::<Palette>();
    if palette.get_chrome_family().as_str() != chrome_family {
        palette.set_chrome_family(chrome_family.into());
    }
    set_if!(window.get_minimal_ui(), |v| window.set_minimal_ui(v), flag("minimalui"));
    set_if!(window.get_nav_rail_visible(), |v| window.set_nav_rail_visible(v), prefs::nav_rail_visible(settings));
    let next_compact = flag("compactexplorer");
    if window.get_explorer_compact() != next_compact {
        window.set_explorer_compact(next_compact);
        app.compact_width_initialized.set(false);
    }
    let shortcuts = settings.get("appearance/shortcutsVisible").and_then(Value::as_bool).unwrap_or(keyboard_focus);
    set_if!(window.get_shortcuts_visible(), |v| window.set_shortcuts_visible(v), shortcuts);
    {
        let mut kept = app.prefs.borrow_mut();
        kept.timestamps = flag("timestamps");
        kept.workspace_bar = flag("workspacebar");
    }
    clarp_core::time_format::set_clock_24h(choice("timeformat") == "24h");
    crate::view::set_prompts_folded(flag("foldprompts"));
    sync_modules(app, window);
    crate::mention_view::sync_policy_badge(app, window);
}

/// Applies active feature registrations (local preset intersected with Host
/// module manifests) via the single Desktop composition root.
pub fn sync_modules(app: &App, window: &AppWindow) {
    crate::composition::reconcile(app, window);
}

/// After a setting changed: the engine's own copies, the window, and the
/// rows that show it.
fn changed(app: &Rc<App>, window: &AppWindow, spec: &Spec) {
    app.engine.borrow_mut().reload_preferences();
    apply(app, window);
    // What a row's text or folds depend on: the chats are drawn again.
    if ["timestamps", "timeformat", "foldprompts"].contains(&spec.name) {
        app.rebuild_transcripts();
    }
    if spec.name == "uiscale" {
        rescale(app);
    }
    if spec.name == "chatzoom" {
        note_zoom(window, prefs::number_of(app.engine.borrow().settings(), "chatzoom"));
    }
    // Portraits are made at their device size.
    if spec.name == "avatarsize" || spec.name == "compactexplorer" {
        crate::avatar_view::apply(app, window);
        crate::avatar_view::remake();
    }
    if spec.name == "readingtheme" || spec.name == "interactionmode" || spec.name == "vim" {
        let (theme, chosen) = {
            let engine = app.engine.borrow();
            let theme = prefs::theme_of(engine.settings());
            let chosen = crate::font_view::previewed().or_else(|| engine.font_override(&theme));
            (theme, chosen)
        };
        crate::view::apply_theme(window, &theme, chosen.as_ref());
    }
    if spec.name == "interactionmode" || spec.name == "vim" {
        crate::vim_view::reset();
    }
    if spec.name == "inpanelwebview" || spec.name == "interactionmode" || spec.name == "vim" {
        crate::artifact_panel::sync_webview(app, window);
    }
    app.refresh(&[Change::Panes, Change::Preferences]);
    crate::pump_now(app);
    refresh_views(app, window);
}

/// Shows the chat zoom ("120%") for a moment.
fn note_zoom(window: &AppWindow, percent: f64) {
    window.global::<Look>().set_zoom_note(format!("{percent:.0}%").into());
    let timer = slint::Timer::default();
    timer.start(slint::TimerMode::SingleShot, std::time::Duration::from_millis(1200), || {
        if let Some(window) = crate::window() {
            window.global::<Look>().set_zoom_note("".into());
        }
    });
    ZOOM_NOTE.with(|n| *n.borrow_mut() = Some(timer));
}

/// The interface scale, when it is not the one applied (the window starts
/// on the saved one; checks draw at 1.0 until a check changes it).
fn rescale(app: &App) {
    let scale = prefs::number_of(app.engine.borrow().settings(), "uiscale") as f32;
    if SCALE.with(|s| s.replace(scale)) != scale {
        crate::platform::desktop::set_ui_scale(scale);
    }
}

fn refresh_views(app: &Rc<App>, window: &AppWindow) {
    crate::settings_view::show(app, window);
    crate::commands::refresh_switcher(app, window);
    crate::commands::show_hints(app, window);
}

/// One preference action: `pref-set:NAME=VALUE` (`:set`), `pref-reset-all`,
/// `pref-edit-file`, `pref-export`, `pref-import`, and the chat's zoom
/// (`chat-zoom-in`, `-out`, `-reset`, through its catalogue setting). True
/// when it was one. Stepping and resetting one setting go through the
/// catalogue (`Setting::change`, `Setting::reset`).
pub fn run(app: &Rc<App>, window: &AppWindow, action: &str) -> Option<bool> {
    if let Some(line) = action.strip_prefix("pref-set:") {
        let (name, value) = prefs::split_assignment(line);
        let result = prefs::set_text(app.engine.borrow_mut().settings_mut(), &name, &value);
        return Some(match result {
            Ok(spec) => {
                changed(app, window, spec);
                true
            }
            Err(error) => {
                notice(vec![error]);
                refresh_views(app, window);
                false
            }
        });
    }
    match action {
        // The chat's zoom (Ctrl+= / Ctrl+- / Ctrl+0, Ctrl+wheel); when an
        // artifact viewer is focused/fullscreen/hovered, zoom the artifact.
        "chat-zoom-in" => {
            if crate::artifact_panel::should_handle_zoom(window) {
                crate::artifact_panel::zoom_in(window);
                Some(true)
            } else {
                Some(step_setting(app, window, "chatzoom", 1))
            }
        }
        "chat-zoom-out" => {
            if crate::artifact_panel::should_handle_zoom(window) {
                crate::artifact_panel::zoom_out(window);
                Some(true)
            } else {
                Some(step_setting(app, window, "chatzoom", -1))
            }
        }
        "chat-zoom-reset" => {
            if crate::artifact_panel::should_handle_zoom(window) {
                crate::artifact_panel::zoom_reset(window);
                Some(true)
            } else {
                Some(crate::catalogue::setting("chatzoom").is_some_and(|zoom| zoom.reset(app, window)))
            }
        }
        "pref-reset-all" => {
            reset_all(app, window);
            Some(true)
        }
        "pref-edit-file" => Some(edit_file(app)),
        "pref-export" => Some(export(app, window)),
        "pref-import" => {
            open_import(app, window);
            Some(true)
        }
        _ => None,
    }
}

/// One catalogue setting a step on (the chat's zoom, the window's scale).
pub fn step_setting(app: &Rc<App>, window: &AppWindow, id: &str, delta: i32) -> bool {
    match crate::catalogue::setting(id) {
        Some(setting) => {
            setting.change(app, window, delta);
            true
        }
        None => {
            eprintln!("clarp-slint: no setting {id} to step");
            false
        }
    }
}

/// A colour or font back to the theme's or the default (the catalogue's
/// reset for a setting the value editor sets).
pub fn reset_pref(app: &Rc<App>, window: &AppWindow, name: &str) {
    let Some(spec) = prefs::find(name) else { return };
    let theme = prefs::theme_of(app.engine.borrow().settings());
    prefs::reset(app.engine.borrow_mut().settings_mut(), spec, &theme);
    changed(app, window, spec);
}

/// Every setting back to its default: the preferences in the settings file
/// at once, then the catalogue's settings that are not preferences (the
/// explorer, ...). How many changed.
pub fn reset_all(app: &Rc<App>, window: &AppWindow) -> usize {
    let theme = prefs::theme_of(app.engine.borrow().settings());
    let stored = prefs::reset_all(app.engine.borrow_mut().settings_mut(), &theme);
    everything_changed(app, window);
    let others = crate::catalogue::settings().iter().filter(|s| pref_of(s.id()).is_none()).filter(|s| s.reset(app, window)).count();
    let count = stored + others;
    // i18n: settings notice after Reset all: how many settings went back to their defaults; {n} is the count
    notice(vec![tr!("{n} setting back to the default" | "{n} settings back to the default" % count)]);
    refresh_views(app, window);
    count
}

fn everything_changed(app: &Rc<App>, window: &AppWindow) {
    app.engine.borrow_mut().reload_preferences();
    apply(app, window);
    app.rebuild_transcripts();
    rescale(app);
    crate::avatar_view::apply(app, window);
    crate::avatar_view::remake();
    {
        let (theme, chosen) = {
            let engine = app.engine.borrow();
            let theme = prefs::theme_of(engine.settings());
            let chosen = crate::font_view::previewed().or_else(|| engine.font_override(&theme));
            (theme, chosen)
        };
        crate::view::apply_theme(window, &theme, chosen.as_ref());
    }
    app.refresh(&[Change::Panes, Change::Preferences]);
    crate::pump_now(app);
    refresh_views(app, window);
}

// ---- the value editor and colour picker

fn range_of(spec: &Spec, theme: &str) -> String {
    let default = prefs::display(spec, &prefs::default_value(spec, theme));
    match spec.kind {
        Kind::Number { min, max, unit, zero, .. } => {
            let zero = zero.map(|z| format!(" (0: {z})")).unwrap_or_default();
            // i18n: settings value editor, the default value (lowercase, after the range); {} is the value
            format!("{min}–{max} {unit}{zero} · {}", tr!("default {}", default))
        }
        // i18n: settings value editor, the default value (lowercase, after the range); {} is the value
        Kind::Choice { .. } => tr!("default {}", default),
        // i18n: settings value editor for a colour: the format and the theme's own colour; {} is that colour (#rrggbb stays)
        Kind::Color { .. } => tr!("#rrggbb · the theme's {}", default),
        // i18n: settings value editor: a text setting is empty unless set
        Kind::Text { .. } if default.is_empty() => tr!("empty by default"),
        // i18n: settings value editor, the default value (lowercase, after the range); {} is the value
        Kind::Text { .. } => tr!("default {}", default),
        // i18n: settings value editor for a switch: it is on or off, and its default; {} is the default (on or off)
        Kind::Toggle { .. } => tr!("on or off · default {}", default),
    }
}

/// The value editor for `name`, on its current value.
pub fn open_editor(app: &Rc<App>, window: &AppWindow, name: &str) {
    let Some(spec) = prefs::find(name) else { return };
    let (theme, before, current) = {
        let engine = app.engine.borrow();
        let settings = engine.settings();
        let theme = prefs::theme_of(settings);
        (theme.clone(), prefs::stored(settings, spec, &theme), prefs::shown(settings, spec))
    };
    let editor = window.global::<PrefEditor>();
    editor.set_name(spec.name.into());
    editor.set_label(spec.label.into());
    editor.set_description(spec.description.into());
    editor.set_key(format!(":set {} · {}", spec.name, spec.key).into());
    editor.set_range(range_of(spec, &theme).into());
    let colour = matches!(spec.kind, Kind::Color { .. });
    editor.set_colour(colour);
    // A number is typed bare ("16"), as `:set` takes it.
    let text = match spec.kind {
        Kind::Number { .. } => prefs::current(app.engine.borrow().settings(), spec, &theme).as_f64().map(|n| n.to_string()).unwrap_or(current),
        _ => current,
    };
    editor.set_text(text.clone().into());
    editor.set_error("".into());
    let swatches: Vec<Swatch> = if colour {
        prefs::palette(&theme)
            .into_iter()
            .filter_map(|(role, hex)| crate::view::color(&hex).map(|tint| Swatch { role: role.into(), hex: hex.into(), tint }))
            .collect()
    } else {
        Vec::new()
    };
    editor.set_swatches(ModelRc::new(VecModel::from(swatches)));
    EDITING.with(|e| *e.borrow_mut() = Some(Editing { name: spec.name.to_owned(), theme, before }));
    preview(app, window, &text);
    crate::commands::open_overlay(app, window, EDITOR);
    editor.set_focus_request(editor.get_focus_request() + 1);
}

/// The import path, in the value editor.
pub(crate) fn open_import(app: &Rc<App>, window: &AppWindow) {
    let editor = window.global::<PrefEditor>();
    editor.set_name("import".into());
    // i18n: settings, value editor title for importing a settings file (imperative)
    editor.set_label(tr!("Import settings").into());
    // i18n: settings, value editor description for importing a settings file
    editor.set_description(tr!("A settings file exported from Pod (or written by hand): its valid settings are applied, the rest is reported.").into());
    editor.set_key("".into());
    editor.set_range("".into());
    editor.set_colour(false);
    editor.set_text(export_path().to_string_lossy().into_owned().into());
    editor.set_error("".into());
    editor.set_warnings(ModelRc::new(VecModel::from(Vec::<SharedString>::new())));
    editor.set_swatches(ModelRc::new(VecModel::from(Vec::<Swatch>::new())));
    EDITING.with(|e| *e.borrow_mut() = Some(Editing { name: "import".into(), theme: String::new(), before: None }));
    crate::commands::open_overlay(app, window, EDITOR);
    editor.set_focus_request(editor.get_focus_request() + 1);
}

/// Applies what is typed as it is typed (a value that is not valid yet is
/// said, and changes nothing).
pub(super) fn preview(app: &Rc<App>, window: &AppWindow, text: &str) {
    let Some(editing) = EDITING.with(|e| e.borrow().clone()) else { return };
    let editor = window.global::<PrefEditor>();
    if editing.name == "import" {
        return;
    }
    let Some(spec) = prefs::find(&editing.name) else { return };
    let result = {
        let mut engine = app.engine.borrow_mut();
        let settings = engine.settings_mut();
        let current = prefs::current(settings, spec, &editing.theme);
        prefs::parse(spec, &current, text).and_then(|value| {
            if editing.theme == clarp_core::reading_theme::CUSTOM_ID && let Kind::Color { role } = spec.kind {
                let mut candidate = prefs::themed(settings, &editing.theme);
                candidate.insert(role.into(), value.clone());
                beauty_compiler::validate(candidate)?;
            }
            prefs::set(settings, spec, &editing.theme, value)
        })
    };
    match result {
        Ok(()) => {
            editor.set_error("".into());
            let (warnings, shown) = {
                let engine = app.engine.borrow();
                let settings = engine.settings();
                let warnings = match spec.kind {
                    Kind::Color { role } => prefs::readability_warnings(settings, &editing.theme, role),
                    _ => Vec::new(),
                };
                (warnings, prefs::shown(settings, spec))
            };
            if let Some(color) = crate::view::color(&shown) {
                editor.set_preview(color);
            }
            editor.set_warnings(ModelRc::new(VecModel::from(warnings.into_iter().map(SharedString::from).collect::<Vec<_>>())));
            changed(app, window, spec);
        }
        Err(error) => editor.set_error(error.into()),
    }
}

/// Puts the value from before the editor opened back.
fn restore(app: &Rc<App>, editing: &Editing) {
    let Some(spec) = prefs::find(&editing.name) else { return };
    let mut engine = app.engine.borrow_mut();
    let settings = engine.settings_mut();
    match &editing.before {
        Some(value) => {
            if let Err(error) = prefs::set(settings, spec, &editing.theme, value.clone()) {
                eprintln!("clarp-slint: could not put {} back: {error}", spec.name);
                prefs::reset(settings, spec, &editing.theme);
            }
        }
        None => prefs::reset(settings, spec, &editing.theme),
    }
}

pub fn cancel_editor(app: &Rc<App>, window: &AppWindow) {
    if let Some(editing) = EDITING.with(|e| e.borrow_mut().take())
        && editing.name != "import"
    {
        restore(app, &editing);
        if let Some(spec) = prefs::find(&editing.name) {
            changed(app, window, spec);
        }
    }
    CONFIRMING.with(|c| c.borrow_mut().clear());
    CONFIRMING_CB.with(|c| c.borrow_mut().take());
    crate::commands::close_overlay(app, window);
    refresh_views(app, window);
}

pub(super) fn accept_editor(app: &Rc<App>, window: &AppWindow) {
    let Some(editing) = EDITING.with(|e| e.borrow().clone()) else { return };
    let text = window.global::<PrefEditor>().get_text().to_string();
    if editing.name == "import" {
        if import(app, window, &text) {
            EDITING.with(|e| e.borrow_mut().take());
            crate::commands::close_overlay(app, window);
        }
        return;
    }
    preview(app, window, &text);
    if !window.global::<PrefEditor>().get_error().is_empty() {
        return;
    }
    EDITING.with(|e| e.borrow_mut().take());
    crate::commands::close_overlay(app, window);
    refresh_views(app, window);
}

pub(super) fn reset_editor(app: &Rc<App>, window: &AppWindow) {
    let Some(editing) = EDITING.with(|e| e.borrow().clone()) else { return };
    let Some(spec) = prefs::find(&editing.name) else { return };
    prefs::reset(app.engine.borrow_mut().settings_mut(), spec, &editing.theme);
    let shown = match spec.kind {
        Kind::Number { .. } => prefs::current(app.engine.borrow().settings(), spec, &editing.theme).as_f64().map(|n| n.to_string()).unwrap_or_default(),
        _ => prefs::shown(app.engine.borrow().settings(), spec),
    };
    window.global::<PrefEditor>().set_text(shown.clone().into());
    preview(app, window, &shown);
}

mod files;
pub use files::*;

#[cfg(test)]
mod tests {
    use super::{ShapeInputs, format_shape_key};

    #[test]
    fn shape_key_encodes_all_layout_dimensions_deterministically() {
        let base = ShapeInputs {
            code_size: 95.0,
            paragraph_spacing: 10.0,
            heading_scale: 115.0,
            measure: 72.0,
            bubble_width: 80.0,
            message_spacing: 14.0,
            code_font: "JetBrains Mono",
            font_weight: "400",
            body_size: 15.0,
            body_family: "Inter",
        };
        let a = format_shape_key(&base);
        let b = format_shape_key(&base);
        let c = format_shape_key(&ShapeInputs { font_weight: "500", ..base });
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a, "95/10/115/72/80/14/JetBrains Mono/400/15/Inter");
    }
}
