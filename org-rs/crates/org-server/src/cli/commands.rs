use super::Command::{self, Local, Request};
use org_core::{desk_cards, ApiError};
use org_server::sharing::{check_text, redact_text, valid_slug, Draft, MAX_CONTENT};
use reqwest::Method;
use serde_json::json;
use std::fs::File;
use std::io::{self, Read};

const QUEUE: &str = "/v1/skills/proposals";
const SUBSCRIPTIONS: &str = "/v1/skills/subscriptions";
const DESKS: &str = "/v1/front-desk";

fn usage() -> ApiError {
    ApiError::bad_request("usage", "invalid arguments, see --help")
}

fn read(path: &str) -> Result<String, ApiError> {
    let invalid =
        |_| ApiError::bad_request("invalid_input", "expected UTF-8 input of at most 64 KiB");
    let input: Box<dyn Read> = if path == "-" {
        Box::new(io::stdin())
    } else {
        Box::new(File::open(path).map_err(invalid)?)
    };
    let mut text = String::new();
    input
        .take(MAX_CONTENT as u64 + 1)
        .read_to_string(&mut text)
        .map_err(invalid)?;
    if text.len() > MAX_CONTENT {
        return Err(ApiError::bad_request(
            "invalid_input",
            "input exceeds 64 KiB",
        ));
    }
    Ok(text)
}

fn id(value: &str, prefix: &str) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|s| s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit()))
}

pub(super) fn parse(args: &[&str]) -> Result<Command, ApiError> {
    match args {
        ["skill-draft", "redact", "--file", path] => {
            let input = read(path)?;
            let content = redact_text(&input)?;
            Ok(Local(
                json!({"local_only":true,"changed":content!=input,"content":content}),
            ))
        }
        ["skill-draft", "list"] => Ok(Request(Method::GET, QUEUE.into(), None)),
        ["skill-draft", "subscriptions"] => Ok(Request(Method::GET, SUBSCRIPTIONS.into(), None)),
        ["skill-draft", action @ ("subscribe" | "unsubscribe"), "--scope", scope] => Ok(Request(
            Method::PUT,
            SUBSCRIPTIONS.into(),
            Some(json!({"scope":scope,"enabled":*action=="subscribe"})),
        )),
        ["skill-draft", action @ ("approve" | "reject" | "withdraw"), proposal]
            if id(proposal, "prop_") =>
        {
            Ok(Request(
                Method::POST,
                format!("{QUEUE}/{proposal}/{action}"),
                Some(json!({})),
            ))
        }
        ["skill-draft", flags @ ..] if flags.first().is_some_and(|s| s.starts_with("--")) => {
            propose(flags)
        }
        ["front-desk", "list"] => Ok(Request(Method::GET, DESKS.into(), None)),
        ["front-desk", "inbox"] => Ok(Request(Method::GET, format!("{DESKS}/approvals"), None)),
        ["front-desk", "register", desk, flags @ ..] if valid_slug(desk) => register(desk, flags),
        ["front-desk", "accept", desk] if valid_slug(desk) => Ok(Request(
            Method::POST,
            format!("{DESKS}/{desk}/accept"),
            Some(json!({})),
        )),
        ["front-desk", "remove", desk] if valid_slug(desk) => {
            Ok(Request(Method::DELETE, format!("{DESKS}/{desk}"), None))
        }
        ["front-desk", "ask", desk, flags @ ..] if valid_slug(desk) => ask(desk, flags),
        ["front-desk", "status", desk, approval]
            if valid_slug(desk) && id(approval, desk_cards::PREFIX) =>
        {
            Ok(Request(
                Method::GET,
                format!("{DESKS}/{desk}/requests/{approval}"),
                None,
            ))
        }
        ["front-desk", action @ ("approve" | "reject"), approval]
            if id(approval, desk_cards::PREFIX) =>
        {
            let decision = if *action == "approve" {
                "approved"
            } else {
                "rejected"
            };
            Ok(Request(
                Method::POST,
                format!("/v1/approvals/{approval}/resolve"),
                Some(json!({"decision":decision})),
            ))
        }
        _ => Err(usage()),
    }
}

fn propose(mut flags: &[&str]) -> Result<Command, ApiError> {
    let (mut scope, mut name, mut file, mut description, mut version) =
        (None, None, None, None, None);
    let mut consent = false;
    while !flags.is_empty() {
        match flags {
            ["--consent", rest @ ..] if !consent => {
                consent = true;
                flags = rest;
            }
            [key, value, rest @ ..] if !value.starts_with("--") => {
                let slot = match *key {
                    "--scope" => &mut scope,
                    "--name" => &mut name,
                    "--file" => &mut file,
                    "--description" => &mut description,
                    "--version" => &mut version,
                    _ => return Err(usage()),
                };
                if slot.replace(*value).is_some() {
                    return Err(usage());
                }
                flags = rest;
            }
            _ => return Err(usage()),
        }
    }
    if !consent {
        return Err(ApiError::bad_request(
            "consent_required",
            "review the draft and explicitly pass --consent",
        ));
    }
    let draft = Draft {
        scope: scope.ok_or_else(usage)?.into(),
        name: name.ok_or_else(usage)?.into(),
        version: version.unwrap_or("1.0.0").into(),
        description: description.unwrap_or_default().into(),
        consent,
        content: read(file.ok_or_else(usage)?)?,
    }
    .prepare()?;
    Ok(Request(
        Method::POST,
        QUEUE.into(),
        Some(serde_json::to_value(draft)?),
    ))
}

fn register(desk: &str, mut flags: &[&str]) -> Result<Command, ApiError> {
    let mut group = None;
    let mut owner = None;
    let mut sources = Vec::new();
    while !flags.is_empty() {
        match flags {
            [key, value, rest @ ..] if !value.starts_with("--") => {
                match *key {
                    "--group" if group.is_none() => group = Some(*value),
                    "--owner" if owner.is_none() => owner = Some(*value),
                    "--source" => sources.push(*value),
                    _ => return Err(usage()),
                }
                flags = rest;
            }
            _ => return Err(usage()),
        }
    }
    let group = group.ok_or_else(usage)?;
    if sources.is_empty() {
        return Err(usage());
    }
    Ok(Request(
        Method::POST,
        DESKS.into(),
        Some(json!({
            "desk_id":desk,"group_slug":group,"owner_user_id":owner,"artifact_ids":sources
        })),
    ))
}

fn ask(desk: &str, mut flags: &[&str]) -> Result<Command, ApiError> {
    let mut question = None;
    let mut escalate = None;
    while !flags.is_empty() {
        match flags {
            ["--question", word, rest @ ..] if question.is_none() && !word.starts_with("--") => {
                question = Some(*word);
                flags = rest;
            }
            [flag @ ("--read-only" | "--escalate"), rest @ ..] if escalate.is_none() => {
                escalate = Some(*flag == "--escalate");
                flags = rest;
            }
            _ => return Err(usage()),
        }
    }
    let text = match question.ok_or_else(usage)? {
        "-" => read("-")?,
        text => text.to_string(),
    };
    let question = text.trim();
    check_text(question)?;
    Ok(Request(
        Method::POST,
        format!("{DESKS}/{desk}/ask"),
        Some(json!({"question":question,"escalate":escalate})),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_ids_or_extra_flags_cannot_expand_the_command() {
        for args in [
            &["front-desk", "ask", "../secrets", "--question", "test"][..],
            &["front-desk", "approve", "apr_unrelated"],
            &[
                "front-desk",
                "ask",
                "desk",
                "--question",
                "test",
                "--escalate",
                "--read-only",
            ],
            &["skill-draft", "reject", "prop_../anything"],
            &["skill-draft", "--consent", "--consent", "--file", "-"],
            &[
                "skill-draft",
                "--scope",
                "org",
                "--name",
                "name",
                "--file",
                "-",
            ],
        ] {
            assert!(parse(args).is_err());
        }
    }
}
