use serde_json::{Map, Value};

use crate::media::MediaBook;
use crate::python;

use super::{
    INTEGER_FIELDS, MAX_STORY_VIDEO_DURATION_MS, MAX_STORY_VIDEO_DURATION_SECS, Refused,
    SAFE_INTEGER, STRING_FIELDS, countdown, is_true, refuse, reports, sanitized, whole,
};

/// Checks a payload and makes it what is kept: no hidden blocks, and the fields every kind
/// shares of the type they must be.
pub(super) fn payload(value: Option<&Value>) -> Result<Map<String, Value>, Refused> {
    payload_as(value, false)
}

/// The same, for a page of HTML when `page` is set: its `content` is kept as it was
/// written, since what is a hidden block in a text is markup in a page.
pub(crate) fn payload_as(value: Option<&Value>, page: bool) -> Result<Map<String, Value>, Refused> {
    let given = match value {
        None | Some(Value::Null) => return Ok(Map::new()),
        Some(Value::Object(_)) => value.map(sanitized),
        Some(_) => return refuse("payload must be an object"),
    };
    let Some(Value::Object(mut payload)) = given else {
        return Ok(Map::new());
    };
    let written = value.and_then(|value| value.get("content"));
    if let Some(written) = written.filter(|written| page && !written.is_null()) {
        payload.insert("content".to_string(), written.clone());
    }
    let limit = if payload.contains_key("answer_schema") {
        4 * 1024 * 1024
    } else {
        131_072
    };
    if python::dumps(&Value::Object(payload.clone())).len() > limit {
        return refuse("artifact payload too large");
    }
    for key in STRING_FIELDS {
        if payload.get(key).is_some_and(|value| !value.is_string()) {
            return refuse(format!("payload {key} must be a string"));
        }
    }
    for key in INTEGER_FIELDS {
        match payload.get(key).map(whole) {
            None => {}
            Some(None) => return refuse(format!("payload {key} must be an integer")),
            Some(Some(number)) if number < 0 => {
                return refuse(format!("payload {key} is outside the supported range"));
            }
            Some(Some(_)) => {}
        }
    }
    if let Some(progress) = payload.get("progress") {
        let Some(progress) = progress.as_f64().filter(|_| progress.is_number()) else {
            return refuse("payload progress must be numeric");
        };
        if !(0.0..=1.0).contains(&progress) {
            return refuse("payload progress must be between 0 and 1");
        }
    }
    if payload
        .get("all_day")
        .is_some_and(|value| !value.is_boolean())
    {
        return refuse("payload all_day must be a boolean");
    }
    // An episode of a podcast is a recording with more to it than this Host has yet.
    if payload.contains_key("podcast") {
        return refuse("podcast episodes are not available on this Host yet (the Rust Host)");
    }
    Ok(payload)
}

/// The parts of a URL that say whether it is safe to show: `None` when it is not one.
struct Url<'a> {
    scheme: &'a str,
    host: String,
    userinfo: bool,
    path: &'a str,
}

fn split_url(raw: &str) -> Option<Url<'_>> {
    let (scheme, rest) = match raw.split_once(':') {
        Some((scheme, rest))
            if scheme.starts_with(|c: char| c.is_ascii_alphabetic())
                && scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) =>
        {
            (scheme, rest)
        }
        _ => ("", raw),
    };
    let Some(after) = rest.strip_prefix("//") else {
        return Some(Url {
            scheme,
            host: String::new(),
            userinfo: false,
            path: rest,
        });
    };
    let end = after.find(['/', '?', '#']).unwrap_or(after.len());
    let (netloc, tail) = after.split_at(end);
    let path = tail.split(['?', '#']).next().unwrap_or("");
    let (userinfo, hostport) = match netloc.rsplit_once('@') {
        Some((userinfo, hostport)) => (Some(userinfo), hostport),
        None => (None, netloc),
    };
    let (host, port) = match hostport.strip_prefix('[') {
        Some(bracketed) => {
            let (host, after) = bracketed.split_once(']')?;
            (host, after.strip_prefix(':'))
        }
        None => match hostport.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (hostport, None),
        },
    };
    // A port that is no number, or none a port can be, is no URL.
    if let Some(port) = port.filter(|port| !port.is_empty())
        && port.parse::<u16>().is_err()
    {
        return None;
    }
    // A name and a password before the host are a URL nobody should be sent to. A name
    // that is empty is none.
    let named = userinfo.is_some_and(|userinfo| {
        let (name, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
        !name.is_empty() || !password.is_empty()
    });
    Some(Url {
        scheme,
        host: host.to_lowercase(),
        userinfo: named,
        path,
    })
}

/// Refuses a URL an app should not open: anything but HTTPS to a host, or a path of the
/// Host's own where one is allowed.
fn safe_url(raw: &str, field: &str, allow_relative: bool) -> Result<(), Refused> {
    if raw.starts_with('/') && !raw.starts_with("//") {
        return if allow_relative {
            Ok(())
        } else {
            refuse(format!("payload {field} must be an HTTPS URL"))
        };
    }
    match split_url(raw) {
        Some(url) if url.scheme == "https" && !url.host.is_empty() && !url.userinfo => Ok(()),
        _ => refuse(format!(
            "payload {field} must be an HTTPS URL or safe same-origin path"
        )),
    }
}

/// A cell of a table: text, a number a client can hold, a truth value, or nothing.
fn scalar(value: &Value) -> bool {
    match value {
        Value::Null | Value::String(_) | Value::Bool(_) => true,
        Value::Number(number) => match number.as_i64() {
            Some(whole) => whole.abs() <= SAFE_INTEGER,
            None => number.as_f64().is_some_and(f64::is_finite) && !number.is_u64(),
        },
        _ => false,
    }
}

pub(super) fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// What a kind must have, by name.
fn required_fields(kind: &str) -> &'static [&'static str] {
    match kind {
        "document" | "research" => &["content"],
        "countdown" => &["target_at", "time_zone"],
        "html_form" => &["content", "version", "answer_schema"],
        "code_change" => &["repository"],
        "data" => &["columns", "rows"],
        "audio" | "video" | "file" => &["url", "mime_type", "file_name"],
        "release" => &["version"],
        "directory" => &["root", "relative_path"],
        "workflow_run" => &["provider", "run_id", "run_url", "workflow_name"],
        _ => &[],
    }
}

/// Refuses a recording, a film or a file that does not name a file its agent published, as
/// what that file is.
pub(super) fn require_published(
    kind: &str,
    payload: &Map<String, Value>,
    published: &MediaBook,
) -> Result<(), Refused> {
    let field = |name: &str| payload.get(name).map(text_of).unwrap_or_default();
    let mime = field("mime_type");
    let begins = match kind {
        "audio" => "audio/",
        "video" => "video/",
        _ => "",
    };
    if !mime.to_lowercase().starts_with(begins) {
        return refuse(format!(
            "{kind} artifact mime_type must start with {begins}"
        ));
    }
    // Where this Host serves a published file, and nowhere else.
    let url = field("url");
    let plain = |id: &&str| {
        (1..=180).contains(&id.len())
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    };
    let Some(asset_id) = url.strip_prefix("/media/").filter(plain) else {
        return refuse(format!(
            "{kind} artifact url must be a same-origin media path"
        ));
    };
    let Some(asset) = published.own(asset_id) else {
        return refuse(format!(
            "{kind} artifact media asset not found for this session"
        ));
    };
    if asset.mime_type != mime {
        return refuse(format!(
            "{kind} artifact mime_type must match its media asset"
        ));
    }
    if asset.source_name != field("file_name") {
        return refuse(format!(
            "{kind} artifact file_name must match its media asset"
        ));
    }
    Ok(())
}

/// Refuses a payload that cannot show what its kind is for.
pub(super) fn require_payload(
    kind: &str,
    payload: &Map<String, Value>,
    published: &MediaBook,
) -> Result<(), Refused> {
    if matches!(kind, "decision" | "question" | "plan") {
        return Ok(());
    }
    let empty = |key: &str| match payload.get(key) {
        None | Some(Value::Null) => true,
        Some(Value::String(text)) => text.is_empty(),
        Some(Value::Object(fields)) => fields.is_empty(),
        // A table may be empty; nothing else that is a list may.
        Some(Value::Array(items)) => items.is_empty() && !(kind == "data" && key == "rows"),
        Some(_) => false,
    };
    let missing: Vec<&str> = required_fields(kind)
        .iter()
        .copied()
        .filter(|key| empty(key))
        .collect();
    if !missing.is_empty() {
        return refuse(format!(
            "{kind} artifact requires payload field(s): {}",
            missing.join(", ")
        ));
    }
    for field in ["source_url", "thumbnail_url"] {
        if let Some(url) = payload.get(field).filter(|url| is_true(url)) {
            safe_url(&text_of(url), field, field == "thumbnail_url")?;
        }
    }
    match kind {
        "countdown" => countdown::validate(payload),
        "data" => require_table(payload),
        "research" => {
            let none = Value::Array(Vec::new());
            let sources = payload.get("sources").unwrap_or(&none).as_array();
            let Some(sources) = sources.filter(|list| {
                list.iter()
                    .all(|item| item.is_object() && source(item).is_some())
            }) else {
                return refuse(
                    "research artifact sources must contain string title and url fields",
                );
            };
            for (_, url) in sources.iter().filter_map(source) {
                safe_url(url, "sources.url", false)?;
            }
            Ok(())
        }
        "directory" => {
            let root = payload.get("root").map(text_of).unwrap_or_default();
            let relative = payload
                .get("relative_path")
                .map(text_of)
                .unwrap_or_default();
            if !matches!(root.as_str(), "workspace" | "home") {
                return refuse("directory root must be workspace or home");
            }
            if relative.starts_with('/') || relative.split('/').any(|part| part == "..") {
                return refuse("directory relative_path must stay within its root");
            }
            Ok(())
        }
        "workflow_run" => {
            if payload.get("provider").and_then(Value::as_str) != Some("github") {
                return refuse("workflow_run provider must be github");
            }
            let run_url = payload.get("run_url").map(text_of).unwrap_or_default();
            safe_url(&run_url, "run_url", false)?;
            let a_run = split_url(&run_url).is_some_and(|url| {
                let parts: Vec<&str> = url
                    .path
                    .strip_suffix('/')
                    .unwrap_or(url.path)
                    .split('/')
                    .collect();
                url.host == "github.com"
                    && matches!(parts.as_slice(), ["", owner, repository, "actions", "runs", run]
                        if !owner.is_empty() && !repository.is_empty()
                            && !run.is_empty() && run.bytes().all(|b| b.is_ascii_digit()))
            });
            if !a_run {
                return refuse("workflow_run URL must identify a GitHub Actions run");
            }
            let steps = |field: &str| payload.get(field).and_then(whole).unwrap_or(0);
            let (total, done) = (steps("total_steps"), steps("completed_steps"));
            if total < 0 || done < 0 || (total != 0 && done > total) {
                return refuse("workflow run step counts are invalid");
            }
            Ok(())
        }
        "audio" | "video" | "file" => require_published(kind, payload, published),
        "story" => {
            if let Some(url) = payload.get("url").filter(|url| is_true(url)) {
                safe_url(&text_of(url), "url", true)?;
            }
            if let Some(meta) = payload.get("metadata")
                && !meta.is_object()
            {
                return refuse("story artifact metadata must be an object");
            }
            if is_video_story_payload(payload)
                && let Some(duration_ms) = payload.get("duration_ms").and_then(whole)
                && duration_ms > MAX_STORY_VIDEO_DURATION_MS
            {
                let secs = (duration_ms + 500) / 1_000;
                return refuse(format!(
                    "story video duration is {secs}s, exceeding the {MAX_STORY_VIDEO_DURATION_SECS}s single-clip story limit; record or trim a short highlight clip (<= {MAX_STORY_VIDEO_DURATION_SECS}s), use `clarp-story publish --split` to split into sequential labelled parts, or publish a regular `video` artifact for full-length recordings"
                ));
            }
            Ok(())
        }
        "html_form" => reports::contract(payload),
        _ => Ok(()),
    }
}

/// True when a `story` payload describes a video clip.
fn is_video_story_payload(payload: &Map<String, Value>) -> bool {
    if let Some(mime) = payload.get("mime_type").and_then(Value::as_str)
        && mime.trim().to_ascii_lowercase().starts_with("video/")
    {
        return true;
    }
    if let Some(kind) = payload
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|meta| meta.get("media_kind"))
        .and_then(Value::as_str)
        && kind.trim().eq_ignore_ascii_case("video")
    {
        return true;
    }
    if let Some(url) = payload.get("url").and_then(Value::as_str)
        && has_video_extension(url)
    {
        return true;
    }
    if let Some(name) = payload.get("file_name").and_then(Value::as_str)
        && has_video_extension(name)
    {
        return true;
    }
    false
}

fn has_video_extension(raw: &str) -> bool {
    let trimmed = raw.trim();
    let without_fragment = trimmed.split('#').next().unwrap_or(trimmed);
    let without_query = without_fragment
        .split('?')
        .next()
        .unwrap_or(without_fragment);
    let last = without_query.rsplit('/').next().unwrap_or(without_query);
    let Some((_, ext)) = last.rsplit_once('.') else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "mov" | "m4v" | "webm"
    )
}

/// A source of a piece of research: its title and where it is.
fn source(item: &Value) -> Option<(&str, &str)> {
    let title = item.get("title").and_then(Value::as_str)?;
    Some((title, item.get("url").and_then(Value::as_str)?))
}

/// A table: named columns, rows of as many cells, and a chart that names columns it has.
fn require_table(payload: &Map<String, Value>) -> Result<(), Refused> {
    let columns: Option<Vec<&str>> = payload
        .get("columns")
        .and_then(Value::as_array)
        .filter(|columns| !columns.is_empty())
        .and_then(|columns| columns.iter().map(Value::as_str).collect());
    let Some(columns) = columns.filter(|names| names.iter().all(|name| !name.trim().is_empty()))
    else {
        return refuse("data artifact columns must be a non-empty string array");
    };
    if columns.len() > 30 {
        return refuse("data artifact cannot contain more than 30 columns");
    }
    let rows: Option<Vec<&Vec<Value>>> = payload
        .get("rows")
        .and_then(Value::as_array)
        .and_then(|rows| rows.iter().map(Value::as_array).collect());
    let Some(rows) = rows else {
        return refuse("data artifact rows must be an array of arrays");
    };
    if rows.len() > 500 {
        return refuse("data artifact cannot contain more than 500 rows");
    }
    if rows.iter().any(|row| row.len() != columns.len()) {
        return refuse("data artifact rows must match the column count");
    }
    if rows.iter().any(|row| row.iter().any(|cell| !scalar(cell))) {
        return refuse("data artifact cells must be strings, numbers, booleans, or null");
    }
    let Some(chart) = payload.get("chart").filter(|chart| !chart.is_null()) else {
        return Ok(());
    };
    if !chart_is_typed(chart) {
        return refuse("data artifact chart must use a supported typed specification");
    }
    let named = |field: &str| {
        chart
            .get(field)
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
    };
    let category = named("category_column").unwrap_or(columns[0]);
    let value = named("value_column").unwrap_or_else(|| columns.get(1).copied().unwrap_or(""));
    let (Some(_), Some(value_at)) = (
        columns.iter().position(|name| *name == category),
        columns.iter().position(|name| *name == value),
    ) else {
        return refuse("data artifact chart columns must exist in the dataset");
    };
    if rows.is_empty() || rows.iter().any(|row| !row[value_at].is_number()) {
        return refuse("data artifact chart value column must contain numbers");
    }
    Ok(())
}

fn chart_is_typed(chart: &Value) -> bool {
    chart.is_object()
        && matches!(
            chart.get("kind").and_then(Value::as_str),
            Some("bar" | "line")
        )
        && ["category_column", "value_column"]
            .iter()
            .all(|field| chart.get(field).is_none_or(Value::is_string))
}

/// Whether a field of a payload is of the type it is shown as.
pub(super) fn shown_as_it_is(key: &str, value: &Value) -> bool {
    let strings = |value: &Value| {
        value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    };
    match key {
        "progress" => value
            .as_f64()
            .is_some_and(|progress| value.is_number() && (0.0..=1.0).contains(&progress)),
        "all_day" | "read_only" => value.is_boolean(),
        // What a page may reach is shown when it is a list this Host would keep.
        "connect_origins" => reports::connect_origins(value).is_ok(),
        "columns" | "recipients" | "artifact_ids" | "asset_ids" => strings(value),
        "rows" => value.as_array().is_some_and(|rows| {
            rows.iter()
                .all(|row| row.as_array().is_some_and(|cells| cells.iter().all(scalar)))
        }),
        "sources" => value.as_array().is_some_and(|sources| {
            sources.iter().all(|source| {
                source.is_object()
                    && source.get("title").is_some_and(Value::is_string)
                    && source.get("url").is_some_and(Value::is_string)
            })
        }),
        "chart" => chart_is_typed(value),
        "metadata" => value.is_object(),
        key if INTEGER_FIELDS.contains(&key) => value.is_i64() || value.is_u64(),
        _ => value.is_string(),
    }
}

