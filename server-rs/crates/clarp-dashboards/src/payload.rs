//! The JSON answered for the dashboard routes.

use std::path::Path;

use serde_json::{Value, json};

use crate::discover::{resolved_icon, resolved_kind, resolved_title};
use crate::model::{ActionRequest, Dashboard};

/// What a dashboard's command said: its stdout, its stderr, and whether it succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub stdout: String,
    pub stderr: String,
    pub ok: bool,
}

/// `GET /dashboards`.
pub fn list(root: &Path, dashboards: &[Dashboard]) -> Value {
    let items: Vec<Value> = dashboards.iter().map(summary).collect();
    json!({
        "dashboards": items,
        "dir": root.to_string_lossy(),
    })
}

/// One dashboard as it is listed.
pub fn summary(d: &Dashboard) -> Value {
    let kind = resolved_kind(&d.manifest, &d.source);
    json!({
        "id": d.id,
        "title": resolved_title(&d.id, &d.manifest, &d.source),
        "subtitle": d.manifest.subtitle.clone().unwrap_or_default(),
        "icon": resolved_icon(&d.manifest, kind),
        "kind": kind,
        "order": d.manifest.order.unwrap_or(1000),
        "refresh_interval_sec": d.manifest.refresh_interval_sec.unwrap_or(0),
        "updated_at": d.updated_at,
        "has_command": d.manifest.command.as_deref().is_some_and(|c| !c.trim().is_empty()),
        "has_action_command": d.manifest.action_command.as_deref().is_some_and(|c| !c.trim().is_empty()),
    })
}

/// `GET /dashboards/{id}`: the summary with its `html` or `spec`, given what its live
/// `command` said (`ran`, `None` when it has none) or why it could not be run.
pub fn dashboard(root: &Path, found: Dashboard, ran: Option<Result<Ran, String>>) -> Value {
    let kind = resolved_kind(&found.manifest, &found.source);
    let mut html_out: Option<String> = None;
    let mut spec_out: Option<Value> = found.manifest.spec.clone();
    let mut error_out: Option<String> = None;

    match ran {
        Some(Ok(Ran {
            stdout,
            stderr,
            ok: true,
        })) => {
            if kind == "html" {
                html_out = Some(stdout);
            } else {
                match serde_json::from_str::<Value>(&stdout) {
                    Ok(val) => spec_out = Some(val),
                    Err(e) => {
                        error_out = Some(format!(
                            "command returned invalid JSON: {e}{}",
                            if stderr.trim().is_empty() {
                                String::new()
                            } else {
                                format!(" ({})", stderr.trim())
                            }
                        ));
                    }
                }
            }
        }
        Some(Ok(Ran { stderr, .. })) => {
            error_out = Some(if stderr.trim().is_empty() {
                "dashboard command exited with non-zero status".to_string()
            } else {
                stderr.trim().to_string()
            });
        }
        Some(Err(why)) => error_out = Some(why),
        None => {}
    }

    if kind == "html" && html_out.is_none() {
        if let Some(inline) = found.manifest.html.clone() {
            html_out = Some(inline);
        } else {
            match std::fs::read_to_string(found.html_path(root)) {
                Ok(content) => html_out = Some(content),
                Err(e) => error_out = Some(format!("could not read HTML file: {e}")),
            }
        }
    }

    let mut body = summary(&found);
    if let Some(obj) = body.as_object_mut() {
        if let Some(html) = html_out {
            obj.insert("html".to_string(), Value::String(html));
        }
        if let Some(spec) = spec_out {
            obj.insert("spec".to_string(), spec);
        }
        if let Some(err) = error_out {
            obj.insert("error".to_string(), Value::String(err));
        }
        if let Some(cmd) = found.manifest.command {
            obj.insert("command".to_string(), Value::String(cmd));
        }
        if let Some(cmd) = found.manifest.action_command {
            obj.insert("action_command".to_string(), Value::String(cmd));
        }
    }
    body
}

/// `POST /dashboards/{id}/action` on a dashboard without an `action_command`.
pub fn acknowledged(req: &ActionRequest) -> Value {
    json!({
        "ok": true,
        "action": req.action,
        "refresh": true,
        "message": "Action acknowledged (no action_command configured on dashboard).",
    })
}

/// `POST /dashboards/{id}/action`, after its `action_command` ran.
pub fn action(req: &ActionRequest, ran: Ran) -> Value {
    let Ran { stdout, stderr, ok } = ran;
    let trimmed_out = stdout.trim().to_string();
    let message = if ok {
        if trimmed_out.is_empty() {
            format!("Ran {}", req.action)
        } else {
            trimmed_out.clone()
        }
    } else if !stderr.trim().is_empty() {
        stderr.trim().to_string()
    } else {
        format!("Action {} failed", req.action)
    };
    json!({
        "ok": ok,
        "action": req.action,
        "stdout": trimmed_out,
        "stderr": stderr.trim(),
        "message": message,
        "refresh": true,
    })
}
