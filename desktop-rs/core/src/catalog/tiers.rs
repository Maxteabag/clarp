//! Session-facing routing options. Keep service identifiers and organization
//! administration fields out of the text supplied to the UI.
use crate::tr;
use serde_json::{Value, json};

pub const GATEWAY: &str = "gateway";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tier {
    pub id: String,
    pub label: String,
    pub default: bool,
    pub efforts: Vec<String>,
    pub default_effort: String,
}

pub fn tier_text(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()
        && !text
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word.eq_ignore_ascii_case(GATEWAY)))
    .then_some(text)
}

// Earlier Hosts used several names for the same routing service. Treat a
// whole heading as metadata, but keep operational details in longer messages.
fn legacy_tier_heading(field: &str) -> bool {
    let mut words = field
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .peekable();
    for prefix in ["pod", "managed"] {
        if words
            .peek()
            .is_some_and(|word| word.eq_ignore_ascii_case(prefix))
        {
            words.next();
        }
    }
    words
        .next()
        .is_some_and(|word| word.eq_ignore_ascii_case(GATEWAY))
        && words.next().is_none()
}

/// Host-generated status text can repeat the transport or the profile id.
/// Never inspect the conversation itself, including message previews.
pub fn tier_status(text: &str, backend: &str, model: &str) -> Option<String> {
    // A profile id can be an ordinary word ("Reading local files").
    // Only treat it as metadata when it occupies a whole field.
    let metadata = |field: &str| {
        let field = field.trim();
        !field.is_empty()
            && (field == model
                || field.eq_ignore_ascii_case(backend)
                || field.eq_ignore_ascii_case(GATEWAY))
    };
    let service = |word: &str| {
        !word.is_empty()
            && (word.eq_ignore_ascii_case(GATEWAY) || word.eq_ignore_ascii_case(backend))
    };
    let separator = |c: char| !c.is_alphanumeric();
    if text.is_empty() || (!text.split('·').any(metadata) && !text.split(separator).any(service)) {
        return None;
    }
    let mut fields = Vec::new();
    let mut parts = text.split('·').map(str::trim).filter(|s| !s.is_empty());
    while let Some(field) = parts.next() {
        // A status may still name the previous profile after a switch.
        // The field after a standalone service is its model, even if stale.
        if service(field) || legacy_tier_heading(field) {
            parts.next();
            continue;
        }
        if metadata(field) || matches!(field, "low" | "medium" | "high") {
            continue;
        }
        // Retain the reason and countdown when a service is unavailable.
        let mut line = String::new();
        for token in field.split_inclusive(separator) {
            let word = token.trim_end_matches(separator);
            if service(word) {
                // i18n: Chats, generic name in a managed status line when no tier label is available.
                line.push_str(&tr!("Tier"));
                line.push_str(&token[word.len()..]);
            } else {
                line.push_str(token);
            }
        }
        fields.push(line);
    }
    Some(fields.join(" · "))
}

pub fn tiers(values: &[Value]) -> Vec<Tier> {
    let mut result = Vec::<Tier>::new();
    for value in values {
        let id = value["id"].as_str().unwrap_or_default().trim();
        if id.is_empty() || result.iter().any(|tier| tier.id == id) {
            continue;
        }
        let mut efforts = Vec::new();
        if value["supports_effort"].as_bool() == Some(true) {
            for id in ["low", "medium", "high"] {
                if value.get("supported_efforts").is_none_or(|items| {
                    items
                        .as_array()
                        .is_some_and(|items| items.iter().any(|item| item == id))
                }) {
                    efforts.push(id.to_owned());
                }
            }
        }
        let default_effort = value["default_effort"].as_str().unwrap_or("medium");
        result.push(Tier {
            id: id.to_owned(),
            label: value["label"]
                .as_str()
                .and_then(tier_text)
                .unwrap_or_default()
                .to_owned(),
            default: value["default"].as_bool() == Some(true),
            default_effort: efforts
                .iter()
                .find(|id| *id == default_effort)
                .cloned()
                .unwrap_or_default(),
            efforts,
        });
    }
    result
}

pub fn selected_tier<'a>(tiers: &'a [Tier], model: &str) -> Option<&'a Tier> {
    if model.is_empty() {
        tiers
            .iter()
            .find(|tier| tier.default)
            .or_else(|| tiers.first())
    } else {
        tiers.iter().find(|tier| tier.id == model)
    }
}

/// A missing selection in an existing chat does not prove that today's
/// launch default was applied to it.
pub fn session_label(tiers: &[Tier], model: &str, snapshot: &str) -> String {
    tier_label(if model.is_empty() { &[] } else { tiers }, model, snapshot)
}

pub fn tier_label(tiers: &[Tier], model: &str, snapshot: &str) -> String {
    tier_text(snapshot)
        .or_else(|| selected_tier(tiers, model).and_then(|t| tier_text(&t.label)))
        .map(str::to_owned)
        // i18n: Chats, tier label for a session whose original tier is unavailable.
        .unwrap_or_else(|| tr!("Tier"))
}

impl Tier {
    pub fn choice(&self) -> Value {
        // i18n: Tier picker, fallback option title when the supplied label is private.
        json!({"id":self.id, "label":tier_text(&self.label).map(str::to_owned).unwrap_or_else(|| tr!("Tier"))})
    }

    pub fn effort_choices(&self) -> Vec<Value> {
        self.efforts
            .iter()
            .map(|id| {
                let label = match id.as_str() {
                    // i18n: Tier picker, lowest reasoning effort.
                    "low" => tr!("Low"),
                    // i18n: Tier picker, standard reasoning effort.
                    "medium" => tr!("Medium"),
                    // i18n: Tier picker, highest reasoning effort.
                    "high" => tr!("High"),
                    _ => id.clone(),
                };
                json!({"id":id,"label":label})
            })
            .collect()
    }
}
