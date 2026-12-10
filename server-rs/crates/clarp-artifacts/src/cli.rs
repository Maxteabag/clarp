//! Pure CLI parser and payload builders for `clarp-agent-artifacts`.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

/// Valued CLI options accepted by every user-request command (`decision`, `question`, `input`).
pub const ASK_VALUED: [&str; 11] = [
    "--context",
    "--bio",
    "--cards",
    "--photo",
    "--photos",
    "--reference",
    "--priority-reason",
    "--urgency",
    "--effort",
    "--deadline-at",
    "--expires-at",
];

/// Parsed command-line arguments: positionals, valued `--opt` options, and boolean `--flag`s.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    pub positional: Vec<String>,
    pub options: BTreeMap<String, String>,
    pub flags: BTreeSet<String>,
}

impl Parsed {
    pub fn option(&self, name: &str) -> Option<&str> {
        self.options.get(name).map(String::as_str)
    }

    /// Reads an option constrained to a fixed set of valid choices.
    pub fn choice(
        &self,
        name: &str,
        among: &[&str],
        otherwise: &str,
    ) -> Result<String, String> {
        let given = self.option(name).unwrap_or(otherwise);
        if among.contains(&given) {
            return Ok(given.to_string());
        }
        let known: Vec<String> = among.iter().map(|word| format!("'{word}'")).collect();
        Err(format!(
            "argument {name}: invalid choice: '{given}' (choose from {})",
            known.join(", ")
        ))
    }

    /// Reads an optional base-10 integer option.
    pub fn whole(&self, name: &str) -> Result<Option<i64>, String> {
        match self.option(name) {
            None => Ok(None),
            Some(given) => given
                .trim()
                .parse()
                .map(Some)
                .map_err(|_| format!("argument {name}: invalid int value: '{given}'")),
        }
    }
}

/// Parses CLI arguments into positional values, valued options, and boolean flags.
/// Positional names wrapped in `[...]` are optional.
pub fn parse(
    args: &[String],
    valued: &[&str],
    flags: &[&str],
    names: &[&str],
) -> Result<Parsed, String> {
    let mut parsed = Parsed::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (name, attached) = match arg.split_once('=') {
            Some((name, value)) if name.starts_with("--") => (name, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        if valued.contains(&name) {
            let Some(value) = attached.or_else(|| args.next().cloned()) else {
                return Err(format!("argument {name}: expected one argument"));
            };
            parsed.options.insert(name.to_string(), value);
        } else if flags.contains(&name) {
            if let Some(value) = attached {
                return Err(format!(
                    "argument {name}: ignored explicit argument '{value}'"
                ));
            }
            parsed.flags.insert(name.to_string());
        } else if arg.starts_with("--") {
            return Err(format!("unrecognized arguments: {arg}"));
        } else {
            parsed.positional.push(arg.clone());
        }
    }
    let required: Vec<&str> = names
        .iter()
        .copied()
        .filter(|name| !name.starts_with('['))
        .collect();
    if parsed.positional.len() < required.len() {
        let missing = &required[parsed.positional.len()..];
        return Err(format!(
            "the following arguments are required: {}",
            missing.join(", ")
        ));
    }
    if parsed.positional.len() > names.len() {
        let extra = &parsed.positional[names.len()..];
        return Err(format!("unrecognized arguments: {}", extra.join(" ")));
    }
    Ok(parsed)
}

/// Parses a JSON string that must decode to a JSON object.
pub fn json_object(given: &str, what: &str) -> Result<Map<String, Value>, String> {
    match serde_json::from_str(given).map_err(|error| error.to_string())? {
        Value::Object(fields) => Ok(fields),
        _ => Err(format!("{what} must be a JSON object")),
    }
}

/// Extracts repeated `--connect ORIGIN` / `--connect=ORIGIN` arguments from a CLI slice.
pub fn extract_connect_args(rest: &[String]) -> Result<(Vec<String>, Vec<String>), String> {
    let (mut connect, mut others) = (Vec::new(), Vec::new());
    let mut args = rest.iter();
    while let Some(arg) = args.next() {
        if arg == "--connect" {
            let Some(origin) = args.next() else {
                return Err("argument --connect: expected one argument".to_string());
            };
            connect.push(origin.clone());
        } else if let Some(origin) = arg.strip_prefix("--connect=") {
            connect.push(origin.to_string());
        } else {
            others.push(arg.clone());
        }
    }
    Ok((connect, others))
}

/// Validates and normalizes the 2..=3 JSON choice objects for `clarp-agent-artifacts question`.
pub fn validate_question_options(given: &str) -> Result<(Vec<Value>, Vec<String>), String> {
    let options: Value = serde_json::from_str(given).map_err(|error| error.to_string())?;
    let Some(list) = options
        .as_array()
        .filter(|list| (2..=3).contains(&list.len()))
    else {
        return Err("questions require two or three options".to_string());
    };
    let mut normalized = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    for option in list {
        let known = |key: &String| matches!(key.as_str(), "id" | "label" | "description");
        let Some(fields) = option.as_object().filter(|fields| fields.keys().all(known)) else {
            return Err("each option must contain id, label and optional description".to_string());
        };
        let mut entry = Map::new();
        for key in ["id", "label", "description"] {
            let none = json!("");
            let value = fields.get(key).unwrap_or(&none).as_str();
            let Some(value) =
                value.filter(|value| key == "description" || !value.trim().is_empty())
            else {
                return Err("each option needs nonempty string id and label".to_string());
            };
            entry.insert(key.to_string(), json!(value.trim()));
        }
        let id = entry["id"].as_str().unwrap_or("").to_string();
        if ids.contains(&id) {
            return Err("option IDs must be unique".to_string());
        }
        ids.push(id);
        normalized.push(Value::Object(entry));
    }
    Ok((normalized, ids))
}

/// Parses and validates `decision`, `question`, and `input` CLI commands into the Host POST body.
pub fn build_ask_body(
    cmd: &str,
    args: &[String],
    now_ms: i64,
) -> Result<(Map<String, Value>, bool), String> {
    let mut valued: Vec<&str> = ASK_VALUED.to_vec();
    let mut flags = vec!["--blocks-progress", "--dry-run"];
    valued.push("--expires-in");
    let names: &[&str] = match cmd {
        "decision" => &[
            "session",
            "title",
            "question",
            "yes_label",
            "no_label",
            "[payload_json]",
        ],
        "input" => {
            valued.extend(["--hint", "--payload"]);
            &["session", "title", "question"]
        }
        _ => {
            valued.extend(["--recommend", "--payload"]);
            flags.push("--no-custom");
            &["session", "title", "question", "options_json"]
        }
    };
    let parsed = parse(args, &valued, &flags, names)?;
    let at = |index: usize| parsed.positional.get(index).map_or("", String::as_str);
    let payload_json = match cmd {
        "decision" => parsed.positional.get(5).map_or("{}", String::as_str),
        _ => parsed.option("--payload").unwrap_or("{}"),
    };
    let hint = parsed.choice("--hint", &["text", "one_time_code"], "text")?;
    let urgency = parsed.choice("--urgency", &["normal", "time_sensitive"], "normal")?;
    let effort = parsed.choice("--effort", &["quick", "short", "review"], "review")?;
    let deadline_at = parsed.whole("--deadline-at")?;
    let mut expires_at = parsed.whole("--expires-at")?;
    let expires_in = parsed.whole("--expires-in")?;
    let mut payload = json_object(payload_json, "payload")?;
    if at(2).trim().is_empty() {
        return Err("question must not be blank".to_string());
    }
    let bio = parsed.option("--bio").unwrap_or("").trim();
    if !bio.is_empty() {
        payload.insert("bio".to_string(), json!(bio));
    }
    let mut cards: Vec<Value> = match payload.get("cards").and_then(Value::as_array) {
        Some(existing) => existing.clone(),
        None => Vec::new(),
    };
    if let Some(raw_cards) = parsed.option("--cards") {
        let parsed_cards: Value = serde_json::from_str(raw_cards)
            .map_err(|error| format!("argument --cards: invalid JSON: {error}"))?;
        let Some(list) = parsed_cards.as_array() else {
            return Err("argument --cards must be a JSON array of card objects".to_string());
        };
        for item in list {
            if !item.is_object() {
                return Err("each entry in --cards must be a JSON object".to_string());
            }
            cards.push(item.clone());
        }
    }
    if let Some(photo) = parsed
        .option("--photo")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        cards.push(json!({ "type": "photo", "url": photo }));
    }
    if let Some(raw_photos) = parsed.option("--photos") {
        let parsed_photos: Value = serde_json::from_str(raw_photos)
            .map_err(|error| format!("argument --photos: invalid JSON: {error}"))?;
        let Some(list) = parsed_photos.as_array() else {
            return Err("argument --photos must be a JSON array".to_string());
        };
        for entry in list {
            if let Some(path) = entry.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                cards.push(json!({ "type": "photo", "url": path }));
            } else if let Some(obj) = entry.as_object() {
                let mut slide = obj.clone();
                slide.insert("type".to_string(), json!("photo"));
                if !slide.contains_key("url")
                    && let Some(path) = slide.get("path").cloned()
                {
                    slide.insert("url".to_string(), path);
                }
                cards.push(Value::Object(slide));
            } else {
                return Err(
                    "each entry in --photos must be a path/URL string or object".to_string()
                );
            }
        }
    }
    if !cards.is_empty() {
        payload.insert("cards".to_string(), Value::Array(cards));
    }
    let context_arg = parsed.option("--context").unwrap_or("");
    let effective_context = if context_arg.trim().is_empty() && !bio.is_empty() {
        bio
    } else {
        context_arg
    };
    let blocks_progress = parsed.flags.contains("--blocks-progress");
    let priority_reason = parsed.option("--priority-reason").unwrap_or("");
    if (blocks_progress || urgency != "normal") && priority_reason.trim().is_empty() {
        return Err("blocking or time-sensitive requests require --priority-reason".to_string());
    }
    let mut body = Map::new();
    for (key, value) in [
        ("session", json!(at(0))),
        ("title", json!(at(1))),
        ("question", json!(at(2))),
        ("payload", Value::Object(payload)),
        ("context", json!(effective_context)),
        (
            "reference_id",
            json!(parsed.option("--reference").unwrap_or("")),
        ),
        ("blocks_progress", json!(blocks_progress)),
        ("priority_reason", json!(priority_reason)),
        ("urgency", json!(urgency)),
        ("response_effort", json!(effort)),
    ] {
        body.insert(key.to_string(), value);
    }
    if let Some(seconds) = expires_in {
        if expires_at.is_some() {
            return Err("use --expires-in or --expires-at, not both".to_string());
        }
        if seconds <= 0 {
            return Err("--expires-in must be positive seconds".to_string());
        }
        expires_at = Some(now_ms + seconds * 1_000);
    }
    for (key, value) in [("deadline_at", deadline_at), ("expires_at", expires_at)] {
        if let Some(value) = value {
            if value <= 0 {
                return Err(format!("{key} must be positive epoch milliseconds"));
            }
            body.insert(key.to_string(), json!(value));
        }
    }
    match cmd {
        "decision" => {
            body.insert("yes_label".to_string(), json!(at(3)));
            body.insert("no_label".to_string(), json!(at(4)));
        }
        "input" => {
            body.insert("response_type".to_string(), json!("text_input"));
            body.insert("input_hint".to_string(), json!(hint));
        }
        _ => {
            let (options, ids) = validate_question_options(at(3))?;
            let recommended = parsed.option("--recommend");
            if recommended.is_some_and(|id| !ids.iter().any(|known| known == id)) {
                return Err("--recommend must identify an existing option".to_string());
            }
            body.insert("response_type".to_string(), json!("single_choice"));
            body.insert("options".to_string(), json!(options));
            body.insert(
                "allow_custom_text".to_string(),
                json!(!parsed.flags.contains("--no-custom")),
            );
            body.insert("recommended_option_id".to_string(), json!(recommended));
        }
    }
    Ok((body, parsed.flags.contains("--dry-run")))
}

/// Maps an image file extension to its canonical MIME content type for decision photo cards.
pub fn photo_content_type_for_ext(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "heic" => "image/heic",
        _ => "image/jpeg",
    }
}
