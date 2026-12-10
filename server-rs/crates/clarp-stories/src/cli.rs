//! Pure CLI argument parsing and session resolution for `clarp-story`.

use std::collections::BTreeMap;

/// Help text for the `pod-story` (alias `clarp-story`) agent tool.
pub const USAGE: &str = "usage: pod-story publish [--session SESSION] [--media PATH]... \
[--title TITLE] [--caption TEXT] [--thumbnail PATH] [--url LINK] [--split]\n\
       pod-story [PATH]... [--session SESSION] [--title TITLE] [--caption TEXT] \
[--thumbnail PATH] [--url LINK] [--split]\n\
       pod-story list [--session SESSION]\n\
       pod-story delete ARTIFACT_ID [--session SESSION]\n\n\
Video stories are capped at 90 seconds per clip. Capture or trim a short highlight clip\n\
up front instead of publishing a full video. Pass --split to split a longer video into\n\
sequential labelled 90-second parts (Part 1/N .. Part N/N), or publish full-length\n\
recordings as regular video artifacts.";

/// Parsed `clarp-story publish` (or shorthand) arguments.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PublishArgs {
    pub session: Option<String>,
    pub media: Vec<String>,
    pub title: Option<String>,
    pub caption: Option<String>,
    pub thumbnail: Option<String>,
    pub url: Option<String>,
    pub split: bool,
}

/// Parsed `clarp-story list` arguments.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ListArgs {
    pub session: Option<String>,
}

/// Parsed `clarp-story delete` arguments.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeleteArgs {
    pub artifact_id: String,
    pub session: Option<String>,
}

/// Top-level `clarp-story` invocation dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoryCommand {
    Empty,
    Help,
    Publish(PublishArgs),
    List(ListArgs),
    Delete(DeleteArgs),
}

fn split_option(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((name, value)) if name.starts_with("--") => (name, Some(value)),
        _ => (arg, None),
    }
}

/// Parses a full `clarp-story` argv slice (excluding argv[0]).
pub fn parse_command(argv: &[String]) -> Result<StoryCommand, String> {
    let Some((first, rest)) = argv.split_first() else {
        return Ok(StoryCommand::Empty);
    };
    if matches!(first.as_str(), "-h" | "--help" | "help") {
        return Ok(StoryCommand::Help);
    }
    match first.as_str() {
        "publish" => parse_publish(rest).map(StoryCommand::Publish),
        "list" => parse_list(rest).map(StoryCommand::List),
        "delete" => parse_delete(rest).map(StoryCommand::Delete),
        // Ergonomic shorthand: `clarp-story [PATH] --caption "..."`
        _ => parse_publish(argv).map(StoryCommand::Publish),
    }
}

/// Parses arguments to `clarp-story publish`.
pub fn parse_publish(args: &[String]) -> Result<PublishArgs, String> {
    let mut parsed = PublishArgs::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (name, attached) = split_option(arg);
        match name {
            "--session" | "--media" | "--title" | "--caption" | "--thumbnail" | "--url" => {
                let value = match attached {
                    Some(v) => v.to_string(),
                    None => iter
                        .next()
                        .cloned()
                        .ok_or_else(|| format!("argument {name}: expected one argument"))?,
                };
                match name {
                    "--session" => parsed.session = Some(value),
                    "--media" => parsed.media.push(value),
                    "--title" => parsed.title = Some(value),
                    "--caption" => parsed.caption = Some(value),
                    "--thumbnail" => parsed.thumbnail = Some(value),
                    "--url" => parsed.url = Some(value),
                    _ => unreachable!(),
                }
            }
            "--split" => {
                if attached.is_some() {
                    return Err(format!("argument --split: does not take a value ({arg})"));
                }
                parsed.split = true;
            }
            other if other.starts_with("--") => {
                return Err(format!("unrecognized argument: {arg}"));
            }
            _ => parsed.media.push(arg.clone()),
        }
    }
    Ok(parsed)
}

/// Parses arguments to `clarp-story list`.
pub fn parse_list(args: &[String]) -> Result<ListArgs, String> {
    let mut parsed = ListArgs::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let (name, attached) = split_option(arg);
        match name {
            "--session" => {
                let value = match attached {
                    Some(v) => v.to_string(),
                    None => iter
                        .next()
                        .cloned()
                        .ok_or_else(|| "argument --session: expected one argument".to_string())?,
                };
                parsed.session = Some(value);
            }
            _ => return Err(format!("unrecognized argument: {arg}")),
        }
    }
    Ok(parsed)
}

/// Parses arguments to `clarp-story delete`.
pub fn parse_delete(args: &[String]) -> Result<DeleteArgs, String> {
    let mut parsed = DeleteArgs::default();
    let mut iter = args.iter();
    let mut positional = Vec::new();
    while let Some(arg) = iter.next() {
        let (name, attached) = split_option(arg);
        match name {
            "--session" => {
                let value = match attached {
                    Some(v) => v.to_string(),
                    None => iter
                        .next()
                        .cloned()
                        .ok_or_else(|| "argument --session: expected one argument".to_string())?,
                };
                parsed.session = Some(value);
            }
            other if other.starts_with("--") => {
                return Err(format!("unrecognized argument: {arg}"));
            }
            _ => positional.push(arg.clone()),
        }
    }
    match positional.as_slice() {
        [id] if !id.trim().is_empty() => {
            parsed.artifact_id = id.trim().to_string();
            Ok(parsed)
        }
        [] => Err("the following argument is required: ARTIFACT_ID".to_string()),
        _ => Err(format!(
            "unrecognized arguments: {}",
            positional[1..].join(" ")
        )),
    }
}

/// Resolves the target session from explicit `--session` or environment variables
/// (`POD_SESSION`, `CLARP_SESSION`, then legacy `CLAUDE_PWA_SESSION`).
pub fn resolve_session(
    explicit: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<String, String> {
    if let Some(session) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(session.to_string());
    }
    for key in ["POD_SESSION", "CLARP_SESSION", "CLAUDE_PWA_SESSION"] {
        if let Some(session) = env.get(key).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            return Ok(session.to_string());
        }
    }
    Err("session required (pass --session or set POD_SESSION / CLARP_SESSION / CLAUDE_PWA_SESSION)".to_string())
}
