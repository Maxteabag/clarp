use clarp_core::reading_theme::{FontFamily, FontOverride, ResolvedFont};
use slint::ComponentHandle;

use crate::{AppWindow, Palette, WidgetPalette};

pub(crate) fn color(value: &str) -> Option<slint::Color> {
    let hex = value.strip_prefix('#')?;
    let n = u32::from_str_radix(hex, 16).ok()?;
    Some(match hex.len() {
        6 => slint::Color::from_rgb_u8((n >> 16) as u8, (n >> 8) as u8, n as u8),
        8 => slint::Color::from_argb_u8((n >> 24) as u8, (n >> 16) as u8, (n >> 8) as u8, n as u8),
        _ => return None,
    })
}

/// The installed fonts, as `fc-list` lists them.
pub(crate) struct Fonts {
    /// Every name a family answers to (its other names too).
    names: std::collections::HashSet<String>,
    /// The families, once each, for the font picker.
    list: Vec<FontFamily>,
}

thread_local! {
    /// Installed font families, once they are listed.
    static FONTS: std::cell::RefCell<Option<Fonts>> = const { std::cell::RefCell::new(None) };
}

/// The installed families and whether they are monospace, as
/// `fc-list -f '%{family}\t%{spacing}\n'` prints them.
#[cfg(not(target_os = "macos"))]
fn font_lines() -> Result<String, String> {
    let output = std::process::Command::new("fc-list")
        .args(["-f", "%{family}\\t%{spacing}\\n"])
        .output()
        .map_err(|error| format!("cannot list fonts: {error}"))?;
    if !output.status.success() {
        return Err(format!("fc-list failed: {}", String::from_utf8_lossy(&output.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// macOS has no fontconfig: the system's font folders, scanned, in the
/// same lines (spacing 100 for monospace, 0 otherwise).
#[cfg(target_os = "macos")]
fn font_lines() -> Result<String, String> {
    let mut fonts = fontdb::Database::new();
    fonts.load_system_fonts();
    if fonts.is_empty() {
        return Err("cannot list fonts: no system fonts found".into());
    }
    Ok(fonts
        .faces()
        .filter_map(|face| face.families.first().map(|(name, _)| format!("{name}\t{}\n", if face.monospaced { 100 } else { 0 })))
        .collect())
}

fn list_fonts() -> Result<Fonts, String> {
    let text = font_lines()?;
    let names = text
        .lines()
        .flat_map(|line| line.split('\t').next().unwrap_or_default().split(',').map(|f| f.trim().to_owned()).collect::<Vec<_>>())
        .filter(|f| !f.is_empty())
        .collect();
    Ok(Fonts { names, list: clarp_core::reading_theme::parse_font_list(&text) })
}

/// Reads the installed families off the UI thread, then applies the theme
/// again with the family it can really use (`chosen` is the reader's own,
/// for a window without its app yet).
pub(crate) fn load_fonts(theme: String, chosen: Option<FontOverride>) {
    let spawned = std::thread::Builder::new().name("font-list".into()).spawn(move || {
        let fonts = match list_fonts() {
            Ok(fonts) => fonts,
            Err(error) => {
                eprintln!("clarp-slint: {error}");
                return;
            }
        };
        let applied = slint::invoke_from_event_loop(move || {
            FONTS.with(|f| *f.borrow_mut() = Some(fonts));
            if let Some(window) = crate::window() {
                match crate::app() {
                    Some(app) => apply_app_theme(&app, &window),
                    None => apply_theme(&window, &theme, chosen.as_ref()),
                }
            }
        });
        if let Err(error) = applied {
            eprintln!("clarp-slint: dropped the font list: {error}");
        }
    });
    if let Err(error) = spawned {
        eprintln!("clarp-slint: cannot list fonts: {error}");
    }
}

/// The installed families for the font picker; listed now if the
/// background listing has not answered yet.
pub(crate) fn font_list() -> Vec<FontFamily> {
    if let Some(list) = FONTS.with(|f| f.borrow().as_ref().map(|fonts| fonts.list.clone())) {
        return list;
    }
    match list_fonts() {
        Ok(fonts) => {
            let list = fonts.list.clone();
            FONTS.with(|f| *f.borrow_mut() = Some(fonts));
            list
        }
        Err(error) => {
            eprintln!("clarp-slint: {error}");
            Vec::new()
        }
    }
}

fn installed(family: &str) -> bool {
    FONTS.with(|fonts| fonts.borrow().as_ref().is_none_or(|f| f.names.contains(family)))
}

/// Whether `family` is a monospace family (unknown until the list loads).
fn monospace(family: &str) -> bool {
    family == "monospace" || FONTS.with(|fonts| fonts.borrow().as_ref().is_some_and(|f| f.list.iter().any(|l| l.monospace && l.name == family)))
}

/// Interface font family: proportional sans-serif in Standard mode, and
/// JetBrains Mono in Keyboard focus mode or terminal-styled themes.
pub(crate) fn chrome_family(theme_id: &str, keyboard_focus: bool) -> String {
    use beauty_compiler::grammar::Chrome;
    let grammar = clarp_core::reading_theme::grammar(theme_id);
    if keyboard_focus || grammar.chrome == Chrome::Mono {
        return "JetBrains Mono".to_owned();
    }
    if grammar.chrome == Chrome::Serif {
        return theme_font(&clarp_core::reading_theme::effective(theme_id));
    }
    ["Inter", "Noto Sans", "Liberation Sans", "sans-serif"]
        .into_iter()
        .find(|f| *f == "sans-serif" || installed(f))
        .unwrap_or("sans-serif")
        .to_owned()
}

/// The theme's first installed family (its first choice until the font
/// list is known).
pub(crate) fn theme_font(theme: &clarp_core::json::Object) -> String {
    clarp_core::reading_theme::resolve_font(theme, installed)
}

/// The font `theme` draws in with the reader's `chosen` one over it.
pub(crate) fn resolved_font(theme: &clarp_core::json::Object, chosen: Option<&FontOverride>) -> ResolvedFont {
    clarp_core::reading_theme::resolve(theme, chosen, installed)
}

/// The app's theme with the font the reader sees: the picker's while it is
/// open, else the theme's saved one.
pub(crate) fn apply_app_theme(app: &crate::App, window: &AppWindow) {
    let engine = app.engine.borrow();
    let theme = engine.reading_theme();
    let chosen = crate::font_view::previewed().or_else(|| engine.font_override(&theme));
    drop(engine);
    apply_theme(window, &theme, chosen.as_ref());
}

pub(crate) fn apply_theme(window: &AppWindow, id: &str, chosen: Option<&FontOverride>) {
    let active = clarp_core::reading_theme::effective(id);
    let theme = active.as_ref();
    let design = window.global::<crate::Design>();
    let g = clarp_core::reading_theme::grammar(id);
    crate::avatar_view::set_shape(g.avatar);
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
    let pick = |key: &str| theme.get(key).and_then(|v| v.as_str()).and_then(color);
    let palette = window.global::<Palette>();
    palette.set_light(theme.get("light").and_then(|v| v.as_bool()).unwrap_or(false));
    let pairs: [(&str, &dyn Fn(slint::Color)); 22] = [
        ("shadow", &|c| palette.set_shadow(c)),
        ("scrim", &|c| palette.set_scrim(c)),
        ("window", &|c| palette.set_window(c)),
        ("raised", &|c| palette.set_raised(c)),
        ("sunken", &|c| palette.set_sunken(c)),
        ("control", &|c| palette.set_control(c)),
        ("hover", &|c| palette.set_hover(c)),
        ("border", &|c| palette.set_border(c)),
        ("rule", &|c| palette.set_rule(c)),
        ("text", &|c| palette.set_text(c)),
        ("chromeText", &|c| palette.set_chrome_text(c)),
        ("mutedText", &|c| palette.set_muted(c)),
        ("faintText", &|c| palette.set_faint(c)),
        ("accent", &|c| palette.set_accent(c)),
        ("accentText", &|c| palette.set_accent_text(c)),
        ("bubble", &|c| palette.set_bubble(c)),
        ("success", &|c| palette.set_success(c)),
        ("warning", &|c| palette.set_warning(c)),
        ("danger", &|c| palette.set_danger(c)),
        ("dangerSurface", &|c| palette.set_danger_surface(c)),
        ("link", &|c| palette.set_link(c)),
        ("selection", &|c| palette.set_selection(c)),
    ];
    // The focused frame's colour: the theme's own, else its accent.
    if let Some(focus) = pick("focus").or_else(|| pick("accent")) {
        palette.set_focus(focus);
    }
    // Text selection colours: the theme's own, else a translucent accent wash
    // over the theme's normal text colour.
    if pick("selection").is_none()
        && let Some(accent) = pick("accent")
    {
        palette.set_selection(slint::Color::from_argb_u8(90, accent.red(), accent.green(), accent.blue()));
    }
    if let Some(text) = pick("selectedText").or_else(|| pick("text")) {
        palette.set_selected_text(text);
    }
    for (key, apply) in pairs {
        match pick(key) {
            Some(value) => apply(value),
            None if key != "selection" => eprintln!("clarp-slint: theme {id} has no colour {key}"),
            None => {}
        }
    }
    // The standard widgets follow the theme's light or dark scheme.
    let light = theme.get("light").and_then(|v| v.as_bool()).unwrap_or(false);
    window.global::<WidgetPalette>().set_color_scheme(if light { slint::language::ColorScheme::Light } else { slint::language::ColorScheme::Dark });
    let font = resolved_font(theme, chosen);
    palette.set_body_size(font.size as f32);
    // Code keeps JetBrains Mono unless the reader chose a monospace family.
    let own = chosen.is_some_and(|c| !c.family.is_empty()) && font.missing.is_none();
    palette.set_code_family(if own && monospace(&font.family) { font.family.as_str() } else { "JetBrains Mono" }.into());
    palette.set_body_family(font.family.into());
    let keyboard_focus = window.global::<crate::Look>().get_keyboard_focus();
    palette.set_chrome_family(chrome_family(id, keyboard_focus).into());
    // A working row's shimmer, per tone.
    let shimmer = |tone: &str| crate::live_view::shimmer_colours(theme, tone).and_then(|(low, high)| Some((color(&low)?, color(&high)?)));
    match (shimmer("accent"), shimmer("mutedText")) {
        (Some((accent_low, accent_high)), Some((muted_low, muted_high))) => {
            palette.set_shimmer_accent_low(accent_low);
            palette.set_shimmer_accent_high(accent_high);
            palette.set_shimmer_muted_low(muted_low);
            palette.set_shimmer_muted_high(muted_high);
        }
        _ => eprintln!("clarp-slint: theme {id} has no shimmer colours"),
    }
    // The reader's own colours and size over the theme's.
    crate::look::over_theme(window, id);
}
