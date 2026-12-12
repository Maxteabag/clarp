use serde_json::{Map, Value, json};

use crate::reading_theme::{self, CUSTOM_ID, CUSTOM_KEY};
use crate::settings::Settings;
use crate::tr;

use super::{
    COLOR_OVERRIDES_KEY, FONT_OVERRIDES_KEY, Kind, SECTIONS, Scope, Spec, THEME_KEY, default_value, display,
    display_local, section, set, specs, theme_of, validate,
};
use super::io::{decode, encode, options_of, plain};

/// What is wrong with the stored settings, one line each; the window reads
/// each of these as its default meanwhile.
pub fn problems(settings: &Settings) -> Vec<String> {
    let theme = theme_of(settings);
    let mut out = Vec::new();
    if let Some(document) = settings.get(CUSTOM_KEY)
        && let Err(error) = Settings::validate_studio(document).and_then(|studio| Settings::check_custom_colors(&studio, settings.values()))
    {
        out.push(error);
    }
    for spec in specs() {
        match spec.scope {
            Scope::Global => {
                if let Some(Err(error)) = settings.get(spec.key).map(|raw| decode(spec, raw)) {
                    // i18n: Settings file problems and :set errors, shown on the settings page; {0} is the problem (one of the "must be" lines), {1} the default value used instead
                    out.push(tr!("{0}; using {1}", error, display_local(spec, &default_value(spec, &theme))));
                }
            }
            Scope::Theme { .. } => {}
        }
    }
    for key in [FONT_OVERRIDES_KEY, COLOR_OVERRIDES_KEY] {
        let Some(all) = settings.get(key) else { continue };
        let Some(all) = all.as_object() else {
            // i18n: Settings file problems and :set errors, shown on the settings page; {0} a settings-file key (code), {1} the value found; "object of themes" is a JSON object keyed by reading theme
            out.push(tr!("{0} must be an object of themes, not {1}", key, all));
            continue;
        };
        for (theme_id, entry) in all {
            if reading_theme::normalized_theme_id(theme_id) != *theme_id {
                // i18n: Settings file problems and :set errors, shown on the settings page; {0} a settings-file key (code), {1} a reading theme's id that does not exist
                out.push(tr!("{0}: there is no reading theme called {1}", key, theme_id));
            }
            let Some(entry) = entry.as_object() else {
                // i18n: Settings file problems and :set errors, shown on the settings page; {0} a settings-file key and theme (code), {1} the value found; "object" is a JSON object
                out.push(tr!("{0} must be an object, not {1}", format!("{key}.{theme_id}"), entry));
                continue;
            };
            for (field, raw) in entry {
                let spec = specs().iter().find(|s| s.key == key && s.scope == Scope::Theme { field: leak_field(field) });
                match spec {
                    Some(spec) => {
                        if let Err(error) = validate(spec, raw) {
                            // i18n: Settings file problems and :set errors, shown on the settings page; {0} is the problem (one of the "must be" lines), {1} the reading theme's id; the theme's own value is used instead
                            out.push(tr!("{0} (theme {1}); using the theme's", error, theme_id));
                        }
                    }
                    // The font picker keeps the family here too.
                    None if key == FONT_OVERRIDES_KEY && field == "family" => {
                        if !raw.is_string() {
                            // i18n: Settings file problems and :set errors, shown on the settings page; {0} a settings-file key (code), {1} the value found
                            out.push(tr!("{0} must be a font name, not {1}", format!("{key}.{theme_id}.family"), raw));
                        }
                    }
                    // i18n: Settings file problems and :set errors, shown on the settings page; {0} a settings-file key and theme (code), {1} the entry's name that is not known
                    None => out.push(tr!("{0}: unknown entry {1}", format!("{key}.{theme_id}"), field)),
                }
            }
        }
    }
    out
}

/// The `&'static` field name equal to `field`, among the theme-scoped specs.
fn leak_field(field: &str) -> &'static str {
    specs()
        .iter()
        .find_map(|s| match s.scope {
            Scope::Theme { field: f } if f == field => Some(f),
            _ => None,
        })
        .unwrap_or("")
}

/// The keys this registry owns (the rest of the file is the window's
/// state: drafts, layouts, key bindings, the connection).
pub fn keys() -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = specs().iter().map(|s| s.key).collect();
    keys.push(CUSTOM_KEY);
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Whether a setting key may be exported or imported from a shared settings
/// JSON file. Credential backend / shell command settings are local-only to
/// prevent arbitrary command execution when importing untrusted settings files.
pub fn is_portable_key(key: &str) -> bool {
    !key.starts_with("credentials/")
}

/// The preferences as a file to keep or share: every portable key this registry
/// owns that is set, plus a version and where it came from.
pub fn export(settings: &Settings) -> Value {
    let mut out = Map::new();
    out.insert("clarpSettingsVersion".into(), json!(1));
    // Never share a dangling selection or attach an orphaned override to
    // an unrelated custom theme on the destination.
    if let Some(document) = settings.get(CUSTOM_KEY)
        && let Ok(verified) = Settings::validate_studio(document)
    {
        out.insert(CUSTOM_KEY.into(), Value::Object(verified.spec));
    }
    for key in keys() {
        if !is_portable_key(key) || key == CUSTOM_KEY {
            continue;
        }
        let Some(mut value) = settings.get(key).cloned() else { continue };
        if !out.contains_key(CUSTOM_KEY) {
            if key == THEME_KEY && is_custom(&value) {
                continue;
            }
            if matches!(key, FONT_OVERRIDES_KEY | COLOR_OVERRIDES_KEY)
                && let Some(themes) = value.as_object_mut()
                && themes.remove(CUSTOM_ID).is_some() && themes.is_empty()
            {
                continue;
            }
        }
        out.insert(key.to_owned(), value);
    }
    Value::Object(out)
}

fn is_custom(value: &Value) -> bool {
    value.as_str().is_some_and(|id| id.eq_ignore_ascii_case(CUSTOM_ID))
}

/// Applies an exported file: its keys this registry owns that hold valid
/// values (for the per-theme objects, each valid entry); the rest is
/// reported, not applied. Keys missing from it keep their value. Returns
/// (applied values, problems).
pub fn import(settings: &mut Settings, file: &Value) -> (usize, Vec<String>) {
    let Some(object) = file.as_object() else {
        // i18n: Settings > Import settings…, a problem with the imported file, listed on the settings page; the whole file was not read
        return (0, vec![tr!("the file is not a JSON object of settings")]);
    };
    let mut problems = Vec::new();
    // Stage the incoming document first. Validation must never consult or
    // temporarily replace the destination slot for a custom dependency.
    let mut updates = Map::new();
    let mut overrides = Vec::new();
    let mut custom_colors = Map::new();
    let mut studio = match object.get(CUSTOM_KEY).map(Settings::validate_studio).transpose() {
        Ok(studio) => studio,
        Err(error) => {
            // i18n: Settings, Theme Studio, import warning, {} is the theme validation problem
            problems.push(tr!("{}; skipped", error));
            None
        }
    };
    let has_studio = studio.is_some();
    let known = keys();
    for (key, value) in object {
        if key == "clarpSettingsVersion" || key == "$schema" || key == CUSTOM_KEY {
            continue;
        }
        if !is_portable_key(key) {
            // i18n: Settings > Import settings…, a problem with the imported file, listed on the settings page; {} is a local-only setting key (code) that is refused on import for security
            problems.push(tr!("{} cannot be imported for security; skipped", key));
            continue;
        }
        if !known.contains(&key.as_str()) {
            // i18n: Settings > Import settings…, a problem with the imported file, listed on the settings page; {} is a key in the file (code) that is no setting
            problems.push(tr!("{} is not a setting; skipped", key));
            continue;
        }
        if key == FONT_OVERRIDES_KEY || key == COLOR_OVERRIDES_KEY {
            let Some(themes) = value.as_object() else {
                // i18n: Settings > Import settings…, a problem with the imported file, listed on the settings page; {} a settings-file key (code); "object of themes" is a JSON object keyed by reading theme
                problems.push(tr!("{} must be an object of themes; skipped", key));
                continue;
            };
            for (theme_id, entry) in themes {
                let known_theme = if theme_id == CUSTOM_ID {
                    has_studio
                } else {
                    reading_theme::normalized_theme_id(theme_id) == *theme_id
                };
                if !known_theme {
                    // i18n: Settings > Import settings…, a problem with the imported file, listed on the settings page; {0} a settings-file key (code), {1} a reading theme's id that does not exist
                    problems.push(tr!("{0}: there is no reading theme called {1}; skipped", key, theme_id));
                    continue;
                }
                let Some(entry) = entry.as_object() else {
                    // i18n: Settings > Import settings…, a problem with the imported file, listed on the settings page; {} a settings-file key and theme (code); "object" is a JSON object
                    problems.push(tr!("{} must be an object; skipped", format!("{key}.{theme_id}")));
                    continue;
                };
                for (field, raw) in entry {
                    let spec = specs().iter().find(|s| s.key == key && s.scope == Scope::Theme { field: leak_field(field) });
                    let checked = match spec {
                        Some(spec) => validate(spec, raw),
                        None if key == FONT_OVERRIDES_KEY && field == "family" && raw.is_string() => Ok(raw.clone()),
                        // i18n: Settings file problems and :set errors, shown on the settings page; {0} a settings-file key and theme (code), {1} the entry's name that is not known
                        None => Err(tr!("{0}: unknown entry {1}", format!("{key}.{theme_id}"), field)),
                    };
                    match checked {
                        Ok(valid) if key == COLOR_OVERRIDES_KEY && theme_id == CUSTOM_ID => {
                            custom_colors.insert(field.clone(), valid);
                        }
                        Ok(valid) => overrides.push((key, theme_id, field, valid)),
                        Err(error) => {
                            // i18n: Settings > Import settings…, a problem with the imported file, listed on the settings page; {} is the problem (one of the "must be" lines); that value was not applied
                            problems.push(tr!("{}; skipped", error))
                        }
                    }
                }
            }
            continue;
        }
        if key == THEME_KEY && is_custom(value) {
            if has_studio {
                updates.insert(key.clone(), Value::from(CUSTOM_ID));
            } else {
                // i18n: Settings, Theme Studio, import warning for a missing custom document
                problems.push(tr!("The custom selection needs a valid Studio theme in the same file."));
            }
            continue;
        }
        let spec = specs().iter().find(|s| s.key == key && s.scope == Scope::Global);
        match spec.map(|spec| decode(spec, value)) {
            // A local custom label is not a portable theme identifier.
            Some(Ok(decoded)) if key == THEME_KEY && is_custom(&decoded) => {
                // i18n: Settings, Theme Studio, import warning for an unresolved custom theme id
                problems.push(tr!("Use the custom theme id with its Studio theme document."));
            }
            Some(Ok(_)) => {
                updates.insert(key.clone(), value.clone());
            }
            Some(Err(error)) => {
                // i18n: Settings > Import settings…, a problem with the imported file, listed on the settings page; {} is the problem (one of the "must be" lines); that value was not applied
                problems.push(tr!("{}; skipped", error))
            }
            // i18n: Settings > Import settings…, a problem with the imported file, listed on the settings page; {} is a key in the file (code) that is no setting
            None => problems.push(tr!("{} is not a setting; skipped", key)),
        }
    }
    if updates.is_empty() && overrides.is_empty() && !has_studio {
        return (0, problems);
    }
    // Merge only imported fields into the latest file under the writer
    // lock. No intermediate state can select the wrong Studio document.
    let mut applied = 0;
    let result = settings.update(|_, current| {
        if let Some(incoming) = &studio {
            match import_colors(current, &incoming.spec, custom_colors, &mut problems) {
                Ok(count) => applied += 1 + count,
                Err(error) => {
                    // The destination has an override incompatible with this
                    // document. Never silently clear it or rebind dependencies.
                    if updates.get(THEME_KEY).is_some_and(is_custom) {
                        updates.remove(THEME_KEY);
                    }
                    overrides.retain(|(_, theme, _, _)| *theme != CUSTOM_ID);
                    studio = None;
                    // i18n: Settings import, a Studio theme conflicts with saved colours. {} is the compiler diagnostic.
                    let warning = tr!("Skipped the Studio theme and its settings because of saved colours: {}", error);
                    if updates.is_empty() && overrides.is_empty() {
                        return Err(warning);
                    }
                    problems.push(warning);
                }
            }
        }
        applied += updates.len() + overrides.len();
        current.extend(updates);
        for (key, theme, field, value) in overrides {
            let themes = object_at(current, key);
            object_at(themes, theme).insert(field.clone(), value);
        }
        Ok(studio)
    });
    if let Err(error) = result {
        problems.push(error);
        return (0, problems);
    }
    (applied, problems)
}

/// Validate the whole batch first: two colours may only work together.
/// For a bad batch keep each independently safe edit, never dropping an
/// existing override when an incoming replacement fails.
fn import_colors(
    current: &mut Map<String, Value>,
    document: &Map<String, Value>,
    incoming: Map<String, Value>,
    problems: &mut Vec<String>,
) -> Result<usize, String> {
    let saved = colors(current, CUSTOM_ID);
    let mut merged = saved.cloned().unwrap_or_default();
    let mut count = incoming.len();
    merged.extend(incoming.clone());
    if check_palette(document, Some(&merged)).is_err() {
        merged = saved.cloned().unwrap_or_default();
        for (role, value) in incoming {
            let mut next = merged.clone();
            next.insert(role.clone(), value);
            match check_palette(document, Some(&next)) {
                Ok(()) => merged = next,
                Err(error) => {
                    count -= 1;
                    // i18n: Settings import, rejected Studio colour. {0} is the field path, {1} the compiler diagnostic.
                    problems.push(tr!("{0}: {1}; skipped", format!("{COLOR_OVERRIDES_KEY}.{CUSTOM_ID}.{role}"), error));
                }
            }
        }
        check_palette(document, Some(&merged))?;
    }
    if count != 0 {
        object_at(current, COLOR_OVERRIDES_KEY).insert(CUSTOM_ID.into(), Value::Object(merged));
    }
    Ok(count)
}

fn object_at<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let value = map.entry(key).or_insert_with(|| Value::Object(Map::new()));
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value.as_object_mut().expect("object initialized above")
}

/// A JSON Schema of the settings file, so an editor that reads
/// `"$schema"` explains, completes and checks every setting.
pub fn schema() -> Value {
    let mut properties = Map::new();
    for spec in specs() {
        let doc = format!("{}: {} (:set {}; aliases: {})", spec.label, spec.description, spec.name, spec.aliases.join(", "));
        let theme = reading_theme::default_theme_id();
        let property = match (spec.scope, spec.kind) {
            (Scope::Theme { .. }, _) => continue,
            (_, Kind::Toggle { default, inverted }) => json!({"type": "boolean", "default": default != inverted}),
            (_, Kind::Number { min, max, zero, .. }) => {
                let minimum = if zero.is_some() { 0.0 } else { min };
                json!({"type": "number", "minimum": minimum, "maximum": max, "default": default_value(spec, theme)})
            }
            (_, Kind::Choice { indexed: true, .. }) => {
                json!({"type": "integer", "minimum": 0, "maximum": options_of(spec).len().saturating_sub(1), "default": encode(spec, &default_value(spec, theme))})
            }
            (_, Kind::Choice { .. }) => {
                let mut ids = options_of(spec).into_iter().map(|(id, _)| id).collect::<Vec<_>>();
                if spec.key == THEME_KEY && !ids.iter().any(|id| id == CUSTOM_ID) {
                    ids.push(CUSTOM_ID.to_owned());
                }
                json!({"type": "string", "enum": ids, "default": default_value(spec, theme)})
            }
            (_, Kind::Color { .. }) => json!({"type": "string", "pattern": "^#([0-9a-fA-F]{3}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$"}),
            (_, Kind::Text { default }) if default.is_empty() => json!({"type": "string", "default": default}),
            (_, Kind::Text { default }) => json!({"type": "string", "minLength": 1, "default": default}),
        };
        let mut property = property;
        if let Some(object) = property.as_object_mut() {
            object.insert("description".into(), Value::from(doc));
        }
        properties.insert(spec.key.to_owned(), property);
    }
    properties.insert(CUSTOM_KEY.into(), json!({
        "type": "object",
        "description": "Theme Studio document validated before the custom reading theme can be selected."
    }));
    let roles: Map<String, Value> = specs()
        .iter()
        .filter_map(|s| match s.kind {
            Kind::Color { role } => Some((
                role.to_owned(),
                json!({"type": "string", "pattern": "^#([0-9a-fA-F]{3}|[0-9a-fA-F]{6}|[0-9a-fA-F]{8})$", "description": format!("{}: {}", s.label, s.description)}),
            )),
            _ => None,
        })
        .collect();
    properties.insert(
        COLOR_OVERRIDES_KEY.into(),
        json!({"type": "object", "description": "Colour overrides per reading theme: {\"terminal\": {\"text\": \"#ffffff\"}}",
               "additionalProperties": {"type": "object", "properties": roles, "additionalProperties": false}}),
    );
    properties.insert(
        FONT_OVERRIDES_KEY.into(),
        json!({"type": "object", "description": "Font per reading theme: {\"terminal\": {\"family\": \"Iosevka\", \"size\": 16}}",
               "additionalProperties": {"type": "object", "properties": {
                   "family": {"type": "string"},
                   "size": {"type": "number", "minimum": 9, "maximum": 40, "description": "Font size: Size of message text in the chat (:set fontsize)"}}}}),
    );
    json!({
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Pod desktop settings",
        "description": "Every key is optional; a missing key is its default. The window reloads this file when it changes and reports invalid values without applying them. Keys not listed here are the window's own state (drafts, layouts, key bindings).",
        "type": "object",
        "properties": properties,
    })
}

/// The settings as a readable reference (Markdown): every setting with its
/// name, key, default, range and aliases.
pub fn reference() -> String {
    let theme = reading_theme::default_theme_id();
    let mut out = String::from(
        "# Pod desktop settings\n\nEvery setting is in Ctrl+K and in Settings (Ctrl+,), and can be set by name with `:set name=value`. \
         The settings file (`settings.json`) holds only what you changed; delete a key to go back to its default. \
         The window reloads the file when it changes and reports invalid values instead of applying them.\n\n\
         Theme Studio stores its custom theme under `appearance/studioTheme`. Include it when importing a custom selection or overrides.\n\n\
         Colours and the font size belong to the reading theme: they are kept per theme under `appearance/colorOverrides` and `appearance/fontOverrides`.\n",
    );
    for section_name in SECTIONS {
        out.push_str(&format!("\n## {section_name}\n\n| Name | Setting | What it does | Default | Values | Key | Aliases |\n|---|---|---|---|---|---|---|\n"));
        for spec in section(section_name) {
            let values = match spec.kind {
                Kind::Toggle { .. } => "on / off".to_owned(),
                Kind::Number { min, max, step, unit, zero, .. } => {
                    format!("{}–{} {unit}, step {}{}", plain(min), plain(max), plain(step), zero.map(|z| format!("; 0 = {z}")).unwrap_or_default())
                }
                Kind::Choice { .. } => options_of(spec).into_iter().map(|(id, _)| id).collect::<Vec<_>>().join(", "),
                Kind::Color { .. } => "#rrggbb".into(),
                Kind::Text { .. } => "text".into(),
            };
            let key = match spec.scope {
                Scope::Global => format!("`{}`", spec.key),
                Scope::Theme { field } => format!("`{}.<theme>.{field}`", spec.key),
            };
            let default = match spec.kind {
                Kind::Color { .. } => "theme's".to_owned(),
                _ if spec.name == "fontsize" => "theme's".to_owned(),
                _ => display(spec, &default_value(spec, theme)),
            };
            out.push_str(&format!(
                "| `{}` | {} | {} | {} | {} | {} | {} |\n",
                spec.name,
                spec.label,
                spec.description,
                default,
                values,
                key,
                spec.aliases.join(", ")
            ));
        }
    }
    out
}

/// Rows of a colour picker for `role`: the theme's own palette, each
/// distinct colour once (role, hex).
pub fn palette(theme: &str) -> Vec<(String, String)> {
    let theme_object = reading_theme::effective(theme);
    let mut seen = std::collections::HashSet::new();
    specs()
        .iter()
        .filter_map(|s| match s.kind {
            Kind::Color { role } => {
                let value = default_value(s, theme);
                let hex = value.as_str()?.to_owned();
                seen.insert(hex.clone()).then(|| (role.to_owned(), hex))
            }
            _ => None,
        })
        .chain(
            ["selection", "secondary"]
                .iter()
                .filter_map(|role| theme_object.get(*role).and_then(Value::as_str).map(|hex| ((*role).to_owned(), hex.to_owned()))),
        )
        .collect()
}

/// The theme with the user's colour overrides applied.
pub fn themed(settings: &Settings, theme: &str) -> crate::json::Object {
    with_colors(reading_theme::effective(theme).into_owned(), colors(settings.values(), theme))
}

impl Settings {
    pub(crate) fn check_custom_colors(studio: &beauty_compiler::Verified, values: &Map<String, Value>) -> Result<(), String> {
        check_palette(&studio.spec, colors(values, CUSTOM_ID))
    }
}

fn colors<'a>(values: &'a Map<String, Value>, theme: &str) -> Option<&'a Map<String, Value>> {
    values.get(COLOR_OVERRIDES_KEY)?.get(theme)?.as_object()
}

fn check_palette(document: &Map<String, Value>, colors: Option<&Map<String, Value>>) -> Result<(), String> {
    if colors.is_some_and(|fields| !fields.is_empty()) {
        beauty_compiler::validate(with_colors(document.clone(), colors))?;
    }
    Ok(())
}

fn with_colors(mut object: Map<String, Value>, colors: Option<&Map<String, Value>>) -> Map<String, Value> {
    let Some(colors) = colors else { return object };
    for spec in specs() {
        if let Kind::Color { role } = spec.kind
            && let Some(value) = colors.get(role).and_then(|v| validate(spec, v).ok())
        {
            object.insert(role.to_owned(), value);
        }
    }
    object
}

/// The readability rules `role`'s colour now breaks in `theme` with the
/// user's overrides (a warning; the colour is still applied).
pub fn readability_warnings(settings: &Settings, theme: &str, role: &str) -> Vec<String> {
    use crate::readability::{MIN_STATUS_DELTA_E, measure, signal_separation};
    let object = themed(settings, theme);
    let mut out = Vec::new();
    for m in measure(&object) {
        if (m.foreground == role || m.surface.split(|c: char| !c.is_alphanumeric()).any(|w| w == role)) && !m.passes() {
            let (lc, ratio) = m.tier.minimum();
            // i18n: Settings > Colours, warning under a colour that is hard to read; {0} and {1} are colour role names (code), {2} and {5} APCA contrast (Lc) values, {3} and {6} contrast ratios, {4} the kind of text (e.g. body); keep "Lc" and ":1"
            out.push(tr!(
                "{0} on {1} is Lc {2} / {3}:1; {4} text needs Lc {5} / {6}:1",
                m.foreground,
                m.surface,
                format!("{:.0}", m.lc.abs()),
                format!("{:.1}", m.ratio),
                m.tier.name(),
                lc,
                ratio
            ));
        }
    }
    for (vision, (a, b), de) in signal_separation(&object) {
        if (a == role || b == role) && de < MIN_STATUS_DELTA_E {
            // i18n: Settings > Colours, warning under a colour; {0} and {1} are colour role names (code), {2} a kind of colour blindness, {3} the colour difference found, {4} the least needed; keep "ΔE"
            out.push(tr!("{0} and {1} are hard to tell apart with {2} (ΔE {3}, needs {4})", a, b, vision.name(), format!("{de:.0}"), MIN_STATUS_DELTA_E));
        }
    }
    out
}

/// A colour typed into the picker as a stored override for the current
/// theme, and the readability warnings it brings.
pub fn set_color(settings: &mut Settings, role: &str, text: &str) -> Result<Vec<String>, String> {
    let spec = specs().iter().find(|s| s.kind == Kind::Color { role: leak_role(role) }).ok_or_else(|| format!("no colour role {role}"))?;
    let theme = theme_of(settings);
    set(settings, spec, &theme, Value::from(text))?;
    Ok(readability_warnings(settings, &theme, role))
}

fn leak_role(role: &str) -> &'static str {
    specs()
        .iter()
        .find_map(|s| match s.kind {
            Kind::Color { role: r } if r == role => Some(r),
            _ => None,
        })
        .unwrap_or("")
}

/// The words a search can match a setting by: label, name, aliases,
/// section and description.
pub fn search_words(spec: &Spec) -> String {
    format!("{} {} {} {} {}", spec.label, spec.name, spec.aliases.join(" "), spec.section, spec.description).to_lowercase()
}
