//! Native session stores and transcript lookup for Grok Build and Muse Code.

use super::*;

/// Native session stores of Grok Build and Muse Code. Muse Code keeps its own under
/// its data home (`XDG_DATA_HOME`, else `.local/share` of the user's home), as its binary
/// reads it, so what is written here is where the tool looks for it; the override names
/// the store itself, and a Muse run under it is given the data home above it
/// ([`muse_data_home`]).
pub fn native_home(tool: clarp_kernel::grok_muse::Tool, home: &Path) -> PathBuf {
    use clarp_kernel::grok_muse::Tool;
    let named = |variable: &str| {
        std::env::var_os(variable)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    match tool {
        Tool::Grok => named("CLAUDE_PWA_GROK_HOME").unwrap_or_else(|| home.join(".grok")),
        Tool::Muse => named("CLAUDE_PWA_MUSE_HOME").unwrap_or_else(|| {
            named("XDG_DATA_HOME")
                .unwrap_or_else(|| home.join(".local/share"))
                .join("muse")
        }),
    }
}

/// The `XDG_DATA_HOME` a Muse run is given where the store was named outright
/// (`CLAUDE_PWA_MUSE_HOME`): the directory above it, so the tool keeps its sessions
/// where this Host writes and reads them. `None` where the tool's own reading already
/// agrees.
pub fn muse_data_home() -> Option<PathBuf> {
    let store = std::env::var_os("CLAUDE_PWA_MUSE_HOME").filter(|v| !v.is_empty())?;
    PathBuf::from(store)
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
}

fn date_dirs(root: &Path, digits: usize) -> impl Iterator<Item = PathBuf> + use<> {
    files_of(root).into_iter().filter(move |p| {
        p.file_name()
            .and_then(|v| v.to_str())
            .is_some_and(|v| v.len() == digits && v.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn roots(tool: clarp_kernel::grok_muse::Tool, base: &Path) -> Vec<PathBuf> {
    match tool {
        clarp_kernel::grok_muse::Tool::Grok => files_of(base),
        clarp_kernel::grok_muse::Tool::Muse => date_dirs(base, 4)
            .flat_map(|y| date_dirs(&y, 2))
            .flat_map(|m| date_dirs(&m, 2))
            .collect(),
    }
}

fn native_file(tool: clarp_kernel::grok_muse::Tool) -> &'static str {
    match tool {
        clarp_kernel::grok_muse::Tool::Grok => "chat_history.jsonl",
        clarp_kernel::grok_muse::Tool::Muse => "session.jsonl",
    }
}


pub fn native_transcript(
    tool: clarp_kernel::grok_muse::Tool,
    home: &Path,
    id: &str,
) -> Option<String> {
    native_transcript_in(tool, &native_home(tool, home).join("sessions"), id)
}

pub(super) fn native_transcript_in(
    tool: clarp_kernel::grok_muse::Tool,
    sessions: &Path,
    id: &str,
) -> Option<String> {
    use clarp_kernel::grok_muse::Tool;
    if !checked_id(tool.id(), id) {
        return None;
    }
    if tool == Tool::Muse
        && (!(8..=64).contains(&id.len())
            || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
    {
        report_refused_session(tool.id());
        return None;
    }
    let base = sessions.canonicalize().ok()?;
    let mut dirs = roots(tool, &base);
    if tool == Tool::Muse {
        dirs.reverse();
    } else {
        dirs.insert(0, base.clone());
    }
    let file = dirs
        .iter()
        .find_map(|d| confined(tool.id(), &base, &d.join(id).join(native_file(tool))))?;
    Some(String::from_utf8_lossy(&std::fs::read(file).ok()?).into_owned())
}

pub fn native_sessions(
    tool: clarp_kernel::grok_muse::Tool,
    home: &Path,
    cwd: &str,
    limit: usize,
) -> Vec<Value> {
    use clarp_kernel::{grok_muse::Tool, grok_muse_history, told};
    let Ok(base) = native_home(tool, home).join("sessions").canonicalize() else {
        return Vec::new();
    };
    let mut sessions = Vec::new();
    for parent in roots(tool, &base) {
        let decoded = unquoted(&parent.file_name().unwrap_or_default().to_string_lossy());
        if tool == Tool::Grok && !cwd.is_empty() && cwd != decoded {
            continue;
        }
        for dir in files_of(&parent) {
            let Some(file) = confined(tool.id(), &base, &dir.join(native_file(tool))) else {
                continue;
            };
            let Ok(bytes) = std::fs::read(&file) else {
                continue;
            };
            let log = String::from_utf8_lossy(&bytes);
            let (workspace, preview, title) = match tool {
                Tool::Grok => {
                    let turns = grok_muse_history::grok(&log);
                    let preview = turns
                        .iter()
                        .find(|r| r["role"] == "user")
                        .and_then(|r| r["text"].as_str())
                        .unwrap_or("")
                        .to_string();
                    let info: Value = confined(tool.id(), &base, &dir.join("summary.json"))
                        .and_then(|p| std::fs::read(p).ok())
                        .and_then(|b| serde_json::from_slice(&b).ok())
                        .unwrap_or_default();
                    let title = info["generated_title"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or(info["session_summary"].as_str())
                        .unwrap_or("")
                        .to_string();
                    (decoded.clone(), preview, title)
                }
                Tool::Muse => {
                    let mut workspace = String::new();
                    let mut preview = String::new();
                    for r in log
                        .lines()
                        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                    {
                        let p = &r["payload"];
                        let location = match r["payload_type"].as_str() {
                            Some("runtime.session.route_facts") => p["record"]["cwd"].as_str(),
                            Some("runtime.session.metadata") if workspace.is_empty() => {
                                p["record"]["workspace_root"].as_str()
                            }
                            _ => None,
                        };
                        if let Some(s) = location.filter(|s| !s.is_empty()) {
                            workspace = s.into();
                        }
                        if preview.is_empty()
                            && r["payload_type"] == "runtime.session"
                            && p["kind"] == "run"
                            && p["event"]["kind"] == "started"
                        {
                            preview = told::unheaded(p["event"]["prompt"].as_str().unwrap_or(""))
                                .trim()
                                .into();
                        }
                        if !workspace.is_empty() && !preview.is_empty() {
                            break;
                        }
                    }
                    (workspace, preview, String::new())
                }
            };
            if !cwd.is_empty() && workspace != cwd {
                continue;
            }
            sessions.push(json!({"id":dir.file_name().unwrap_or_default().to_string_lossy(),"mtime":written(&file).1,"preview":python::first(&preview,240),"title":title,"cwd":workspace}));
        }
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s["mtime"].as_i64().unwrap_or(0)));
    sessions.truncate(limit);
    sessions
}

