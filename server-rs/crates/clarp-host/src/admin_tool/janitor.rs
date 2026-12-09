//! `clarp-admin janitor` and `clarp-admin trigger` commands.

use axum::http::{Method, StatusCode};
use clarp_kernel::python;
use serde_json::{Value, json};

use super::{not_here, shown, written_from};
use crate::artifact_tool::parse;
use crate::edge::App;
use crate::ids;
use crate::janitors;
use crate::tools::{ToolAnswer, ToolCall};

// ---- clarp-admin janitor --------------------------------------------------------------------

/// A name as it stands in an address: delegates percent-encoding to [`clarp_janitors`].
fn quoted(name: &str) -> String {
    clarp_janitors::percent_encode(name)
}

/// A JSON object an option carries: written out, or `@` and the file it is in.
fn object_of(call: &ToolCall, given: &str) -> Result<serde_json::Map<String, Value>, String> {
    let raw = match given.strip_prefix('@') {
        Some(path) => {
            std::fs::read_to_string(written_from(call, path)).map_err(|error| error.to_string())?
        }
        None => given.to_string(),
    };
    if raw.len() > 1_048_576 {
        return Err("JSON exceeds 1 MiB".to_string());
    }
    match serde_json::from_str(&raw) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(_) => Err("expected a JSON object".to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// One request of the janitors' routes, taken as the Python tool takes an answer: what the
/// Host refuses ends the tool, with the Host's words and the tool's own around them.
async fn janitor_asked(
    app: &App,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, ToolAnswer> {
    let (status, answer) = janitors::asked(app, method, path, body).await;
    if status < 400 {
        return Ok(answer);
    }
    let reason = StatusCode::from_u16(status)
        .ok()
        .and_then(|code| code.canonical_reason());
    Err(ToolAnswer::said(
        1,
        clarp_janitors::format_http_error(status, reason, &answer),
    ))
}

/// A request that changes something: sent, or with `--dry-run` only shown.
async fn janitor_sent(
    app: &App,
    dry: bool,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, ToolAnswer> {
    if dry {
        return Ok(clarp_janitors::build_dry_run_envelope(
            method.as_str(),
            path,
            body,
        ));
    }
    janitor_asked(app, method, path, body.as_ref()).await
}

/// `clarp-admin trigger list`: the triggers a janitor can be given.
pub(super) async fn trigger(app: &App, args: &[String]) -> ToolAnswer {
    if args.first().map(String::as_str) != Some("list") || args.len() != 1 {
        let why = "the following arguments are required: trigger_command";
        return ToolAnswer::said(
            2,
            format!(
                "usage: clarp-admin trigger [-h] {{list}} ...\nclarp-admin trigger: error: {why}"
            ),
        );
    }
    match janitor_asked(app, Method::GET, "/janitor-triggers", None).await {
        Ok(triggers) => shown(&triggers),
        Err(answer) => answer,
    }
}

/// `clarp-admin janitor ...`: the janitors of this Host, read and set by an agent's own
/// tool, and what a run says of itself (`outcome`). Each command asks the Host's own routes
/// what the Python tool asks them (`server/lib/janitor_cli.py`), and prints what it prints.
pub(super) async fn janitor(app: &App, call: &ToolCall, args: &[String]) -> ToolAnswer {
    let usage = |command: &str, why: &str| {
        let named = match command {
            "" => "clarp-admin janitor".to_string(),
            command => format!("clarp-admin janitor {command}"),
        };
        ToolAnswer::said(2, format!("usage: {named} [-h] ...\n{named}: error: {why}"))
    };
    let failed = |why: &str| ToolAnswer::said(1, format!("Janitor request failed: {why}"));
    let Some((command, rest)) = args.split_first() else {
        return usage("", "the following arguments are required: janitor_command");
    };
    let command = command.as_str();
    let set = ["--expected-revision"];
    let (valued, flags, names): (&[&str], &[&str], &[&str]) = match command {
        "list" | "templates" => (&[], &[], &[]),
        "inspect" | "export" => (&[], &[], &["session"]),
        "runs" => (&["--limit"], &[], &["session"]),
        "enable" | "pause" | "remove" | "reset-defaults" => (&set, &["--dry-run"], &["session"]),
        "release" => (
            &["--expected-revision", "--successor", "--successor-revision"],
            &["--dry-run"],
            &["session"],
        ),
        "configure" => (
            &[
                "--expected-revision",
                "--config",
                "--scope",
                "--template",
                "--model",
                "--effort",
            ],
            &["--dry-run"],
            &["session"],
        ),
        "attach" => (
            &["--expected-revision", "--config", "--scope", "--trigger"],
            &["--dry-run"],
            &["session"],
        ),
        "create" => (
            &[
                "--agent",
                "--name",
                "--backend",
                "--cwd",
                "--template",
                "--model",
                "--effort",
                "--config",
                "--scope",
                "--request-id",
            ],
            &["--paused", "--dry-run"],
            &[],
        ),
        "run-context" => (&[], &[], &["run_id"]),
        "review" => (
            &[
                "--session",
                "--state-id",
                "--outcome",
                "--label",
                "--reason",
            ],
            &["--dry-run"],
            &["run_id"],
        ),
        "outcome" => (&["--status", "--summary"], &["--dry-run"], &["run_id"]),
        "migrate-pilot" => return not_here("janitor migrate-pilot"),
        other => {
            let why = format!("argument janitor_command: invalid choice: '{other}'");
            return usage("", &why);
        }
    };
    let parsed = match parse(rest, valued, flags, names) {
        Ok(parsed) => parsed,
        Err(why) => return usage(command, &why),
    };
    let dry = parsed.flags.contains("--dry-run");
    let first = parsed.positional.first().map_or("", String::as_str);
    // What an option has to be before anything is asked: a whole number above nothing, an
    // object, one of a few words; and the options a command cannot do without.
    let positive = |name: &str| match parsed.whole(name) {
        Ok(Some(number)) if number < 1 => {
            Err(format!("argument {name}: must be a positive integer"))
        }
        other => other,
    };
    let carried = |name: &str| match parsed.option(name) {
        None => Ok(None),
        Some(given) => match object_of(call, given) {
            Ok(fields) => Ok(Some(fields)),
            Err(why) => Err(format!("argument {name}: {why}")),
        },
    };
    let needed: &[&str] = match command {
        "outcome" => &["--status", "--summary"],
        "review" => &["--session", "--state-id", "--outcome", "--reason"],
        "attach" => &["--trigger"],
        _ => &[],
    };
    let missing: Vec<&str> = needed
        .iter()
        .copied()
        .filter(|name| parsed.option(name).is_none())
        .collect();
    if !missing.is_empty() {
        let why = format!(
            "the following arguments are required: {}",
            missing.join(", ")
        );
        return usage(command, &why);
    }
    let numbers = (
        positive("--expected-revision"),
        positive("--limit"),
        positive("--successor-revision"),
        positive("--state-id"),
    );
    let (expected, limit, successor_revision, state_id) = match numbers {
        (Ok(expected), Ok(limit), Ok(successor), Ok(state)) => (expected, limit, successor, state),
        (Err(why), ..) | (_, Err(why), ..) | (_, _, Err(why), _) | (_, _, _, Err(why)) => {
            return usage(command, &why);
        }
    };
    let (config, scope) = match (carried("--config"), carried("--scope")) {
        (Ok(config), Ok(scope)) => (config, scope),
        (Err(why), _) | (_, Err(why)) => return usage(command, &why),
    };
    let words = (
        parsed.choice("--status", &["worked", "idle", "failed"], "worked"),
        parsed.choice(
            "--outcome",
            &["changed", "same_task", "insufficient_context", "error"],
            "error",
        ),
    );
    let (status, outcome) = match words {
        (Ok(status), Ok(outcome)) => (status, outcome),
        (Err(why), _) | (_, Err(why)) => return usage(command, &why),
    };
    let option = |name: &str| parsed.option(name).map(str::to_string);
    // What a `configure` or a `create` sends: delegates validation and merging to `clarp_janitors`.
    let configuration = |create: bool| -> Result<serde_json::Map<String, Value>, String> {
        clarp_janitors::build_configuration_body(
            config.as_ref(),
            parsed.option("--template"),
            parsed.option("--model"),
            parsed.option("--effort"),
            scope.as_ref(),
            create,
        )
    };
    // What the tool says before it asks: the id of a request for a new janitor, so that the
    // request can be sent again whatever becomes of its answer.
    let mut said_first = String::new();
    let done: Result<Value, ToolAnswer> = async {
        let path = format!("/janitors/{}", quoted(first));
        let run_path = format!("/janitor-runs/{}", quoted(first));
        // The revision a change says it saw: the one it names, or the one the janitor has.
        let revision = async || -> Result<i64, ToolAnswer> {
            if let Some(expected) = expected {
                return Ok(expected);
            }
            let current = janitor_asked(app, Method::GET, &path, None).await?;
            Ok(current["janitor"]["revision"].as_i64().unwrap_or(0))
        };
        match command {
            "list" => janitor_asked(app, Method::GET, "/janitors", None).await,
            "templates" => {
                let all = janitor_asked(app, Method::GET, "/janitors", None).await?;
                Ok(json!({ "templates": all["templates"] }))
            }
            "inspect" => janitor_asked(app, Method::GET, &path, None).await,
            "runs" => {
                let asked = format!("{path}/runs?limit={}", limit.unwrap_or(30));
                janitor_asked(app, Method::GET, &asked, None).await
            }
            "export" => {
                let asked = format!("{path}/migration-state");
                janitor_asked(app, Method::GET, &asked, None).await
            }
            "reset-defaults" => {
                let body = json!({ "expected_revision": revision().await? });
                let asked = format!("{path}/reset-defaults");
                janitor_sent(app, dry, Method::POST, &asked, Some(body)).await
            }
            "configure" => {
                let mut body = configuration(false).map_err(|why| failed(&why))?;
                body.insert("expected_revision".to_string(), json!(revision().await?));
                let asked = format!("{path}/configure");
                janitor_sent(app, dry, Method::POST, &asked, Some(Value::Object(body))).await
            }
            "attach" => {
                let named = option("--trigger").unwrap_or_default();
                if clarp_janitors::parse_versioned_trigger(&named).is_none() {
                    let why = "--trigger must be a versioned identifier such as agent-work-completed@1";
                    return Err(failed(why));
                }
                let current = janitor_asked(app, Method::GET, &path, None).await?;
                let body = clarp_janitors::build_attach_body(
                    &named,
                    &current["janitor"],
                    expected,
                    config.as_ref(),
                    scope.as_ref(),
                )
                .map_err(|why| failed(&why))?;
                let asked = format!("{path}/configure");
                janitor_sent(app, dry, Method::POST, &asked, Some(body)).await
            }
            "enable" | "pause" => {
                let on = command == "enable";
                let body = json!({ "expected_revision": revision().await?, "enabled": on });
                let asked = format!("{path}/enabled");
                janitor_sent(app, dry, Method::POST, &asked, Some(body)).await
            }
            "remove" => {
                let asked = format!("{path}?expected_revision={}", revision().await?);
                janitor_sent(app, dry, Method::DELETE, &asked, None).await
            }
            "release" => {
                let mut body = json!({ "expected_revision": revision().await? });
                match (option("--successor"), successor_revision) {
                    (Some(successor), given) => {
                        let seen = match given {
                            Some(given) => given,
                            None => {
                                let other = format!("/janitors/{}", quoted(&successor));
                                let other = janitor_asked(app, Method::GET, &other, None).await?;
                                other["janitor"]["revision"].as_i64().unwrap_or(0)
                            }
                        };
                        body["successor_session"] = json!(successor);
                        body["successor_revision"] = json!(seen);
                    }
                    (None, Some(_)) => {
                        return Err(failed("--successor-revision requires --successor"));
                    }
                    (None, None) => {}
                }
                let asked = format!("{path}/release");
                janitor_sent(app, dry, Method::POST, &asked, Some(body)).await
            }
            "create" => {
                let generated = ids::hex(16);
                let plan = clarp_janitors::build_create_body(&clarp_janitors::CreateBodyInput {
                    base_config: config.as_ref(),
                    template: parsed.option("--template"),
                    model: parsed.option("--model"),
                    effort: parsed.option("--effort"),
                    scope: scope.as_ref(),
                    agent: parsed.option("--agent"),
                    name: parsed.option("--name"),
                    backend: parsed.option("--backend"),
                    cwd: parsed.option("--cwd"),
                    explicit_request_id: parsed.option("--request-id"),
                    generated_hex_16: &generated,
                })
                .map_err(|why| failed(&why))?;
                if let Some(request_id) = plan.announced_request_id {
                    said_first = format!("{}\n", python::dumps(&json!({ "request_id": request_id })));
                }
                janitor_sent(
                    app,
                    dry,
                    Method::POST,
                    "/janitors",
                    Some(Value::Object(plan.body)),
                )
                .await
            }
            "run-context" => {
                let asked = format!("{run_path}/context");
                janitor_asked(app, Method::GET, &asked, None).await
            }
            "outcome" => {
                let body = json!({ "activity": status, "summary": option("--summary") });
                let asked = format!("{run_path}/activity");
                janitor_sent(app, dry, Method::POST, &asked, Some(body)).await
            }
            "review" => {
                let label = parsed.option("--label");
                clarp_janitors::validate_review_label(&outcome, label, python::blank)
                    .map_err(failed)?;
                let body = clarp_janitors::build_review_body(
                    parsed.option("--session"),
                    state_id,
                    &outcome,
                    parsed.option("--reason"),
                    label,
                );
                let asked = format!("{run_path}/review");
                janitor_sent(app, dry, Method::POST, &asked, Some(body)).await
            }
            _ => Err(not_here("janitor")),
        }
    }
    .await;
    let mut answer = match done {
        Ok(value) => shown(&value),
        Err(answer) => answer,
    };
    answer.stderr = format!("{said_first}{}", answer.stderr);
    answer
}
