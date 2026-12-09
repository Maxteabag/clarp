use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

use super::{
    ACTION_KEY, Answer, BUTTON_INTENT, Button, ButtonStyle, CATALOG, CATALOG_VERSION, Cell, Chart,
    ChartKind, Column, Element, Field, Form, INTEGER_LIMIT, Kind, MAX_DEPTH, MAX_ELEMENTS,
    MAX_SPEC_BYTES, MAX_STATE_BYTES, Opt, Point, Series, Table, TextSource, Values, X,
    canonical_len, is_identifier, length,
};

/// Component name to the properties it takes, in catalog `version`.
fn component_props(kind: &str, version: i64) -> Option<&'static [&'static str]> {
    Some(match kind {
        "stack" => &["axis"],
        "card" => &["title"],
        "heading" => &["text", "level"],
        "text" => &["text"],
        "text_field" => &["label", "placeholder", "multiline", "value"],
        "toggle" => &["label", "value"],
        "choice" => &["label", "options", "value"],
        "divider" => &[],
        "chart" if version >= 2 => &["kind", "title", "x_label", "y_label", "unit", "decimals", "series"],
        "table" if version >= 2 => &["title", "columns", "rows"],
        "button" if version >= 2 => &["label", "action", "style", "confirm"],
        _ => return None,
    })
}

fn container(kind: &str) -> bool {
    matches!(kind, "stack" | "card")
}


/// What this client makes of a render spec payload.
#[derive(Debug, Clone, PartialEq)]
pub enum Reading {
    Form(Box<Form>),
    /// A catalog, catalog version, component or property this build does
    /// not know.
    NeedsNewer,
    /// Broken against the catalog this build knows; the pointer names the
    /// place, never a value.
    Unreadable(String),
}

/// Reads `payload`, the flat artifact object of the single read or a bare
/// payload.
pub fn read(payload: &Value) -> Reading {
    let Some(object) = payload.as_object() else { return Reading::Unreadable(String::new()) };
    let version = match (object.get("catalog").and_then(Value::as_str), object.get("catalog_version").and_then(as_int)) {
        (Some(CATALOG), Some(version)) if (1..=CATALOG_VERSION).contains(&version) => version,
        _ => return Reading::NeedsNewer,
    };
    match (Reader { payload: object, version }).form() {
        Ok(form) => Reading::Form(Box::new(form)),
        Err(Stop::Newer) => Reading::NeedsNewer,
        Err(Stop::Broken(pointer)) => Reading::Unreadable(pointer),
    }
}

enum Stop {
    Newer,
    Broken(String),
}

fn broken<T>(pointer: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::Broken(pointer.into()))
}

struct Reader<'a> {
    payload: &'a Map<String, Value>,
    /// The catalog version the payload names.
    version: i64,
}

/// What the tree walk collects.
#[derive(Default)]
struct Walk {
    visited: BTreeSet<String>,
    bound: BTreeSet<String>,
    toggles: Vec<String>,
    buttons: Vec<Button>,
}

fn text_in(value: Option<&Value>, pointer: &str, min: usize, max: usize) -> Result<String, Stop> {
    match value.and_then(Value::as_str) {
        Some(text) if (min..=max).contains(&length(text)) => Ok(text.to_owned()),
        _ => broken(pointer),
    }
}

fn closed(object: &Map<String, Value>, allowed: &[&str], pointer: &str) -> Result<(), Stop> {
    let mut extra: Vec<&String> = object.keys().filter(|k| !allowed.contains(&k.as_str())).collect();
    extra.sort();
    match extra.first() {
        Some(key) => broken(format!("{pointer}/{}", if is_identifier(key) { key.as_str() } else { "" })),
        None => Ok(()),
    }
}

fn as_int(value: &Value) -> Option<i64> {
    value.as_i64().filter(|n| n.abs() <= INTEGER_LIMIT)
}

fn optional_text(value: Option<&Value>, pointer: &str, min: usize, max: usize) -> Result<Option<String>, Stop> {
    value.map(|v| text_in(Some(v), pointer, min, max)).transpose()
}

/// A `decimals`: 0 to 6, 0 when absent.
fn decimals(value: Option<&Value>, pointer: &str) -> Result<u32, Stop> {
    match value {
        None => Ok(0),
        Some(v) => match as_int(v) {
            Some(n) if (0..=6).contains(&n) => Ok(n as u32),
            _ => broken(pointer),
        },
    }
}

/// An object with only `allowed` keys.
fn closed_item<'v>(value: &'v Value, allowed: &[&str], pointer: &str) -> Result<&'v Map<String, Value>, Stop> {
    let Some(object) = value.as_object() else { return broken(pointer) };
    closed(object, allowed, pointer)?;
    Ok(object)
}

/// The chart's schema, then what it cannot say, in the Host's order: series
/// names unique, a pie's one series, the total, per series the bar and pie
/// counts, per point one x kind for the whole chart, x unique in its
/// series, numeric x rising, a pie's y not below zero.
fn chart(props: &Map<String, Value>, base: &str) -> Result<Chart, Stop> {
    let at = |name: &str| format!("{base}/{name}");
    let kind = match props.get("kind").and_then(Value::as_str) {
        Some("bar") => ChartKind::Bar,
        Some("line") => ChartKind::Line,
        Some("pie") => ChartKind::Pie,
        _ => return broken(at("kind")),
    };
    let title = optional_text(props.get("title"), &at("title"), 0, 120)?;
    let x_label = optional_text(props.get("x_label"), &at("x_label"), 0, 60)?;
    let y_label = optional_text(props.get("y_label"), &at("y_label"), 0, 60)?;
    let unit = optional_text(props.get("unit"), &at("unit"), 0, 12)?;
    let places = decimals(props.get("decimals"), &at("decimals"))?;
    let raw_series = match props.get("series").and_then(Value::as_array) {
        Some(items) if (1..=6).contains(&items.len()) => items,
        _ => return broken(at("series")),
    };
    let mut series = Vec::new();
    for (index, item) in raw_series.iter().enumerate() {
        let pointer = format!("{base}/series/{index}");
        let object = closed_item(item, &["name", "points"], &pointer)?;
        let name = text_in(object.get("name"), &format!("{pointer}/name"), 1, 60)?;
        let raw_points = match object.get("points").and_then(Value::as_array) {
            Some(items) if (1..=200).contains(&items.len()) => items,
            _ => return broken(format!("{pointer}/points")),
        };
        let mut points = Vec::new();
        for (offset, value) in raw_points.iter().enumerate() {
            let at = format!("{pointer}/points/{offset}");
            let point = closed_item(value, &["x", "y"], &at)?;
            let x = match point.get("x") {
                Some(Value::String(text)) if (1..=60).contains(&length(text)) => X::Category(text.clone()),
                Some(value @ Value::Number(_)) if as_int(value).is_some() => X::Number(as_int(value).unwrap_or_default()),
                _ => return broken(format!("{at}/x")),
            };
            let Some(y) = point.get("y").and_then(as_int) else { return broken(format!("{at}/y")) };
            points.push(Point { x, y });
        }
        series.push(Series { name, points });
    }
    let mut names = BTreeSet::new();
    for (index, one) in series.iter().enumerate() {
        if !names.insert(one.name.as_str()) {
            return broken(format!("{base}/series/{index}/name"));
        }
    }
    if kind == ChartKind::Pie && series.len() != 1 {
        return broken(at("series"));
    }
    if series.iter().map(|s| s.points.len()).sum::<usize>() > 600 {
        return broken(at("series"));
    }
    let mut strings: Option<bool> = None;
    for (index, one) in series.iter().enumerate() {
        let pointer = format!("{base}/series/{index}/points");
        if (kind == ChartKind::Bar && one.points.len() > 60) || (kind == ChartKind::Pie && one.points.len() > 12) {
            return broken(pointer);
        }
        let mut seen = BTreeSet::new();
        let mut last: Option<i64> = None;
        for (offset, point) in one.points.iter().enumerate() {
            let at = format!("{pointer}/{offset}");
            let is_string = matches!(point.x, X::Category(_));
            if strings.is_some_and(|s| s != is_string) || !seen.insert(&point.x) {
                return broken(format!("{at}/x"));
            }
            strings = Some(is_string);
            if let X::Number(number) = point.x {
                if last.is_some_and(|last| number <= last) {
                    return broken(format!("{at}/x"));
                }
                last = Some(number);
            }
            if kind == ChartKind::Pie && point.y < 0 {
                return broken(format!("{at}/y"));
            }
        }
    }
    Ok(Chart { kind, title, x_label, y_label, unit, decimals: places, series })
}

/// Column keys are identifiers and unique; at most 1000 cells; a row names
/// column keys only.
fn table(props: &Map<String, Value>, base: &str) -> Result<Table, Stop> {
    let title = optional_text(props.get("title"), &format!("{base}/title"), 0, 120)?;
    let raw_columns = match props.get("columns").and_then(Value::as_array) {
        Some(items) if (1..=8).contains(&items.len()) => items,
        _ => return broken(format!("{base}/columns")),
    };
    let mut columns: Vec<Column> = Vec::new();
    for (index, item) in raw_columns.iter().enumerate() {
        let pointer = format!("{base}/columns/{index}");
        let object = closed_item(item, &["key", "label", "align", "decimals"], &pointer)?;
        let key = match object.get("key").and_then(Value::as_str) {
            Some(key) if is_identifier(key) && !columns.iter().any(|c| c.key == key) => key.to_owned(),
            _ => return broken(format!("{pointer}/key")),
        };
        let label = text_in(object.get("label"), &format!("{pointer}/label"), 1, 60)?;
        let align = match object.get("align") {
            None => "start",
            Some(v) => v.as_str().unwrap_or_default(),
        };
        if align != "start" && align != "end" {
            return broken(format!("{pointer}/align"));
        }
        let decimals = decimals(object.get("decimals"), &format!("{pointer}/decimals"))?;
        columns.push(Column { key, label, align_end: align == "end", decimals });
    }
    let raw_rows = match props.get("rows").and_then(Value::as_array) {
        Some(items) if items.len() <= 200 && items.len() * columns.len() <= 1000 => items,
        _ => return broken(format!("{base}/rows")),
    };
    let keys: Vec<&str> = columns.iter().map(|c| c.key.as_str()).collect();
    let mut rows = Vec::new();
    for (index, item) in raw_rows.iter().enumerate() {
        let pointer = format!("{base}/rows/{index}");
        let row = closed_item(item, &keys, &pointer)?;
        let mut cells = Vec::new();
        for column in &columns {
            cells.push(match row.get(&column.key) {
                None | Some(Value::Null) => Cell::Empty,
                Some(Value::String(text)) if length(text) <= 200 => Cell::Text(text.clone()),
                Some(Value::Bool(flag)) => Cell::Flag(*flag),
                Some(value @ Value::Number(_)) if as_int(value).is_some() => Cell::Number(as_int(value).unwrap_or_default()),
                _ => return broken(format!("{pointer}/{}", column.key)),
            });
        }
        rows.push(cells);
    }
    Ok(Table { title, columns, rows })
}

fn button(props: &Map<String, Value>, base: &str) -> Result<Button, Stop> {
    let label = text_in(props.get("label"), &format!("{base}/label"), 1, 40)?;
    let action = match props.get("action").and_then(Value::as_str) {
        Some(action) if is_identifier(action) => action.to_owned(),
        _ => return broken(format!("{base}/action")),
    };
    let style = match props.get("style").map(|s| s.as_str().unwrap_or_default()) {
        None | Some("secondary") => ButtonStyle::Secondary,
        Some("primary") => ButtonStyle::Primary,
        Some("destructive") => ButtonStyle::Destructive,
        Some(_) => return broken(format!("{base}/style")),
    };
    let confirm = optional_text(props.get("confirm"), &format!("{base}/confirm"), 1, 200)?;
    Ok(Button { label, action, style, confirm })
}

impl Reader<'_> {
    fn form(&self) -> Result<Form, Stop> {
        let p = self.payload;
        let version = text_in(p.get("version"), "/version", 1, 80)?;
        let Some(spec_value) = p.get("spec") else { return broken("/spec") };
        let Some(spec) = spec_value.as_object() else { return broken("/spec") };
        closed(spec, &["root", "elements", "state"], "/spec")?;
        if canonical_len(spec_value) > MAX_SPEC_BYTES {
            return broken("/spec");
        }
        let (fields, required) = self.schema()?;

        let elements = match spec.get("elements").and_then(Value::as_object) {
            Some(e) if (1..=MAX_ELEMENTS).contains(&e.len()) && e.keys().all(|k| is_identifier(k)) => e,
            _ => return broken("/spec/elements"),
        };
        let root_id = match spec.get("root").and_then(Value::as_str) {
            Some(root) if elements.contains_key(root) => root.to_owned(),
            _ => return broken("/spec/root"),
        };
        let mut walk = Walk::default();
        let root = self.element(&root_id, elements, &fields, 1, false, &mut walk)?;
        // One rooted tree: nothing left over, nothing shared.
        if walk.visited.len() != elements.len() {
            return broken("/spec/elements");
        }
        if !walk.buttons.is_empty() {
            // The action is a required string whose enum is exactly the
            // buttons' actions; no element binds it.
            let at = format!("/answer_schema/properties/{ACTION_KEY}");
            let declared = p.get("answer_schema").and_then(|s| s.get("properties")).and_then(|s| s.get(ACTION_KEY)).and_then(|s| s.get("type"));
            let actions: BTreeSet<&str> = walk.buttons.iter().map(|b| b.action.as_str()).collect();
            let exact = matches!(fields.get(ACTION_KEY), Some(Field::Choice(enum_values))
                if enum_values.len() == actions.len() && enum_values.iter().all(|a| actions.contains(a.as_str())));
            if declared.and_then(Value::as_str) != Some("string") || !exact || !required.contains(ACTION_KEY) || walk.bound.contains(ACTION_KEY) {
                return broken(at);
            }
        }

        let mut initial = Values::new();
        let empty = Value::Object(Map::new());
        let state_value = spec.get("state").unwrap_or(&empty);
        let Some(state) = state_value.as_object().filter(|_| canonical_len(state_value) <= MAX_STATE_BYTES) else {
            return broken("/spec/state");
        };
        for (key, value) in state {
            let pointer = format!("/spec/state/{}", if is_identifier(key) { key.as_str() } else { "" });
            let answer = match (fields.get(key), value) {
                (Some(Field::Str { min, max }), Value::String(text)) => {
                    let count = length(text);
                    if count < *min || max.is_some_and(|max| count > max) {
                        return broken(pointer);
                    }
                    Answer::Str(text.clone())
                }
                (Some(Field::Choice(allowed)), Value::String(chosen)) => {
                    if !allowed.contains(chosen) {
                        return broken(pointer);
                    }
                    Answer::Str(chosen.clone())
                }
                (Some(Field::Boolean), Value::Bool(flag)) => Answer::Bool(*flag),
                (Some(Field::Integer), value) if as_int(value).is_some() && !value.is_boolean() => Answer::Int(as_int(value).unwrap_or_default()),
                _ => return broken(pointer),
            };
            initial.insert(key.clone(), answer);
        }
        for key in &walk.toggles {
            initial.entry(key.clone()).or_insert(Answer::Bool(false));
        }
        // A form with buttons has no submit; without one it needs its submit.
        let (intent, label) = if walk.buttons.is_empty() {
            let Some(submit) = p.get("submit").and_then(Value::as_object) else { return broken("/submit") };
            closed(submit, &["intent", "label"], "/submit")?;
            let intent = match submit.get("intent").and_then(Value::as_str) {
                Some(intent) if is_identifier(intent) => intent.to_owned(),
                _ => return broken("/submit/intent"),
            };
            (intent, text_in(submit.get("label"), "/submit/label", 1, 40)?)
        } else {
            if p.contains_key("submit") {
                return broken("/submit");
            }
            (BUTTON_INTENT.to_owned(), String::new())
        };
        Ok(Form {
            version,
            catalog_version: self.version,
            root,
            submit_intent: intent,
            submit_label: label,
            buttons: walk.buttons,
            fields,
            required,
            initial,
            bound: walk.bound,
            spec: spec_value.clone(),
        })
    }

    fn schema(&self) -> Result<(BTreeMap<String, Field>, BTreeSet<String>), Stop> {
        let base = "/answer_schema";
        let Some(schema) = self.payload.get("answer_schema").and_then(Value::as_object) else { return broken(base) };
        closed(schema, &["type", "properties", "required", "additionalProperties"], base)?;
        if schema.get("type").and_then(Value::as_str) != Some("object") {
            return broken(format!("{base}/type"));
        }
        if schema.get("additionalProperties").is_some_and(|a| a != &Value::Bool(false)) {
            return broken(format!("{base}/additionalProperties"));
        }
        let empty = Map::new();
        let properties = match schema.get("properties") {
            None => &empty,
            Some(Value::Object(p)) if p.keys().all(|k| is_identifier(k)) => p,
            Some(_) => return broken(format!("{base}/properties")),
        };
        let mut fields = BTreeMap::new();
        for (key, value) in properties {
            let pointer = format!("{base}/properties/{key}");
            let Some(property) = value.as_object() else { return broken(pointer) };
            closed(property, &["type", "enum", "minLength", "maxLength"], &pointer)?;
            let kind = property.get("type").map(|t| t.as_str().unwrap_or("\u{0}"));
            if let Some(options) = property.get("enum") {
                let values: Option<Vec<String>> = options.as_array().map(|a| a.iter().map(|v| v.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>()).flatten();
                let ok = matches!(kind, None | Some("string"))
                    && !property.contains_key("minLength")
                    && !property.contains_key("maxLength")
                    && values.as_ref().is_some_and(|v| !v.is_empty() && v.iter().collect::<BTreeSet<_>>().len() == v.len());
                if !ok {
                    return broken(format!("{pointer}/enum"));
                }
                fields.insert(key.clone(), Field::Choice(values.unwrap_or_default()));
                continue;
            }
            match kind {
                Some("string") => {
                    let bound = |name: &str| property.get(name).map(|v| as_int(v).filter(|n| *n >= 0).map(|n| n as usize));
                    let min = match bound("minLength") {
                        None => 0,
                        Some(Some(n)) => n,
                        Some(None) => return broken(pointer),
                    };
                    let max = match bound("maxLength") {
                        None => None,
                        Some(Some(n)) if n >= min => Some(n),
                        Some(_) => return broken(pointer),
                    };
                    fields.insert(key.clone(), Field::Str { min, max });
                }
                Some(kind @ ("boolean" | "integer")) => {
                    if property.contains_key("minLength") || property.contains_key("maxLength") {
                        return broken(pointer);
                    }
                    fields.insert(key.clone(), if kind == "boolean" { Field::Boolean } else { Field::Integer });
                }
                _ => return broken(format!("{pointer}/type")),
            }
        }
        let names: Option<Vec<String>> = match schema.get("required") {
            None => Some(Vec::new()),
            Some(Value::Array(items)) => items.iter().map(|v| v.as_str().map(str::to_owned)).collect(),
            Some(_) => None,
        };
        let Some(names) = names else { return broken(format!("{base}/required")) };
        let required: BTreeSet<String> = names.iter().cloned().collect();
        if required.len() != names.len() || !names.iter().all(|n| fields.contains_key(n)) {
            return broken(format!("{base}/required"));
        }
        Ok((fields, required))
    }

    fn element(&self, id: &str, elements: &Map<String, Value>, fields: &BTreeMap<String, Field>, depth: usize, under_card: bool, walk: &mut Walk) -> Result<Element, Stop> {
        let base = format!("/spec/elements/{id}");
        if depth > MAX_DEPTH || !walk.visited.insert(id.to_owned()) {
            return broken(base);
        }
        let Some(raw) = elements.get(id).and_then(Value::as_object) else { return broken(base) };
        closed(raw, &["type", "props", "children"], &base)?;
        let Some(kind) = raw.get("type").and_then(Value::as_str) else { return broken(format!("{base}/type")) };
        let Some(allowed) = component_props(kind, self.version) else { return Err(Stop::Newer) };
        let empty = Map::new();
        let props = match raw.get("props") {
            None => &empty,
            Some(Value::Object(props)) => props,
            Some(_) => return broken(format!("{base}/props")),
        };
        if !props.keys().all(|k| allowed.contains(&k.as_str())) {
            return Err(Stop::Newer);
        }
        let child_ids: Vec<String> = match raw.get("children") {
            None => Vec::new(),
            Some(Value::Array(items)) => match items.iter().map(|v| v.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>() {
                Some(ids) => ids,
                None => return broken(format!("{base}/children")),
            },
            Some(_) => return broken(format!("{base}/children")),
        };
        if !child_ids.is_empty() && !container(kind) {
            return broken(format!("{base}/children"));
        }
        if kind == "card" && under_card {
            return broken(base);
        }
        let prop = |name: &str| format!("{base}/props/{name}");
        let bind = |check: &dyn Fn(&Field) -> bool, walk: &mut Walk| -> Result<String, Stop> {
            let key = state_key(props.get("value"), "$bindState").ok_or_else(|| Stop::Broken(prop("value")))?;
            match fields.get(&key) {
                Some(field) if check(field) && walk.bound.insert(key.clone()) => Ok(key),
                _ => broken(prop("value")),
            }
        };
        let kind_read = match kind {
            "stack" => {
                let axis = match props.get("axis") {
                    None => "vertical",
                    Some(v) => v.as_str().unwrap_or(""),
                };
                if axis != "vertical" && axis != "horizontal" {
                    return broken(prop("axis"));
                }
                Kind::Stack { horizontal: axis == "horizontal" }
            }
            "card" => Kind::Card { title: props.get("title").map(|t| text_in(Some(t), &prop("title"), 0, 120)).transpose()? },
            "heading" => {
                let level = match props.get("level") {
                    None => 2,
                    Some(v) => as_int(v).unwrap_or(0),
                };
                if !(1..=3).contains(&level) {
                    return broken(prop("level"));
                }
                Kind::Heading { text: text_in(props.get("text"), &prop("text"), 0, 200)?, level: level as u8 }
            }
            "text" => match props.get("text") {
                Some(Value::String(_)) => Kind::Text(TextSource::Literal(text_in(props.get("text"), &prop("text"), 0, 4000)?)),
                value => {
                    let key = state_key(value, "$state").ok_or_else(|| Stop::Broken(prop("text")))?;
                    if !fields.contains_key(&key) {
                        return broken(prop("text"));
                    }
                    Kind::Text(TextSource::State(key))
                }
            },
            "text_field" => {
                let label = text_in(props.get("label"), &prop("label"), 1, 120)?;
                let placeholder = props.get("placeholder").map(|p| text_in(Some(p), &prop("placeholder"), 0, 120)).transpose()?;
                let multiline = match props.get("multiline") {
                    None => false,
                    Some(Value::Bool(flag)) => *flag,
                    Some(_) => return broken(prop("multiline")),
                };
                let key = bind(&|f| matches!(f, Field::Str { .. }), walk)?;
                Kind::TextField { label, placeholder, multiline, key }
            }
            "toggle" => {
                let label = text_in(props.get("label"), &prop("label"), 1, 120)?;
                let key = bind(&|f| *f == Field::Boolean, walk)?;
                walk.toggles.push(key.clone());
                Kind::Toggle { label, key }
            }
            "choice" => {
                let label = text_in(props.get("label"), &prop("label"), 1, 120)?;
                let raw_options = match props.get("options").and_then(Value::as_array) {
                    Some(items) if (2..=12).contains(&items.len()) => items,
                    _ => return broken(prop("options")),
                };
                let mut options = Vec::new();
                for item in raw_options {
                    let Some(option) = item.as_object().filter(|o| o.len() == 2 && o.contains_key("value") && o.contains_key("label")) else {
                        return broken(prop("options"));
                    };
                    options.push(Opt { value: text_in(option.get("value"), &prop("options"), 1, 120)?, label: text_in(option.get("label"), &prop("options"), 1, 120)? });
                }
                // The answer key's enum equals the option values, in order.
                let values: Vec<String> = options.iter().map(|o| o.value.clone()).collect();
                let key = bind(&|f| *f == Field::Choice(values.clone()), walk)?;
                Kind::Choice { label, options, key }
            }
            "chart" => Kind::Chart(chart(props, &format!("{base}/props"))?),
            "table" => Kind::Table(table(props, &format!("{base}/props"))?),
            "button" => {
                let button = button(props, &format!("{base}/props"))?;
                if walk.buttons.iter().any(|b| b.action == button.action) {
                    return broken(prop("action"));
                }
                walk.buttons.push(button.clone());
                Kind::Button(button)
            }
            _ => Kind::Divider,
        };
        let mut children = Vec::new();
        for child in &child_ids {
            children.push(self.element(child, elements, fields, depth + 1, under_card || kind == "card", walk)?);
        }
        Ok(Element { id: id.to_owned(), kind: kind_read, children })
    }
}

/// The key a `{"$state": "/key"}` or `{"$bindState": "/key"}` names.
fn state_key(value: Option<&Value>, operator: &str) -> Option<String> {
    let object = value?.as_object().filter(|o| o.len() == 1)?;
    let key = object.get(operator)?.as_str()?.strip_prefix('/')?;
    is_identifier(key).then(|| key.to_owned())
}

