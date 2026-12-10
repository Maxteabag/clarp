use std::path::{Path, PathBuf};

use clarp_kernel::address::{Local, on_this_machine};

/// The home of whoever runs this Host.
pub fn home() -> PathBuf {
    std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
}

/// The owner's settings file in the configuration folder.
pub(crate) const CONFIG_FILE: &str = "config.toml";

/// The folder `--config` named, fixed once at the start of the process, before anything reads
/// it, and never changed after: what the environment's `XDG_CONFIG_HOME` was to this Host
/// before issue 780, and as global. It is kept here rather than handed down because the
/// readers sit deep in the lanes and workers, which are given no `Config`.
static NAMED_CONFIG: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();

/// Fixes the configuration folder of this process. Only `main` calls it, once; a second call
/// is refused and changes nothing. A process that never calls it (a unit test) has none.
pub fn name_config_dir(dir: Option<PathBuf>) -> Result<(), &'static str> {
    NAMED_CONFIG
        .set(dir)
        .map_err(|_| "the configuration folder was named twice")
}

/// This Rust Host's configuration folder, as `--config` named it: the one place every reader
/// and writer of the owner's settings finds it. `None`: none was named, and nothing of the
/// installed Host's folder is read or written.
pub(crate) fn host_config_dir() -> Option<PathBuf> {
    NAMED_CONFIG.get().cloned().flatten()
}

/// The owner's settings file in that folder, when there is one.
pub(crate) fn host_config_file() -> Option<PathBuf> {
    host_config_dir().map(|dir| dir.join(CONFIG_FILE))
}

/// A path as a person types it on a phone, as a path on this machine: `~` is the home of
/// whoever runs this Host, nothing is that home too, and a path under `/home` that is not
/// there is tried under that home (`/home/projects/site` for `~/projects/site`: the name of
/// the account is what a phone's user leaves out). Written without what does not count: a
/// slash at its end, two slashes in a row, a part that is only a dot.
pub fn typed_path(asked: &str, home: &Path) -> PathBuf {
    let asked = asked.trim();
    let named = match asked.strip_prefix('~') {
        _ if asked.is_empty() => home.to_path_buf(),
        Some("") => home.to_path_buf(),
        Some(under) if under.starts_with('/') => home.join(under.trim_start_matches('/')),
        _ => PathBuf::from(asked),
    };
    let named: PathBuf = named.components().collect();
    if named.exists() || !named.is_absolute() {
        return named;
    }
    match named.strip_prefix("/home") {
        Ok(under) if home.join(under).exists() => home.join(under),
        _ => named,
    }
}

/// The directories a path that is being typed can go on with, twenty at most: for a path
/// that ends in a slash the directories in it, for any other the directories beside it
/// whose names begin as its last part does, whatever the case of the letters. What begins
/// with a dot is left out. Answers where it looked, and what it found there, by name.
///
/// Only a path from the root is looked into: `./` and `../` are not this Host's own
/// directory to show, as on the Python Host. Where nothing can be read, nothing is found.
pub fn directories(asked: &str, home: &Path) -> (String, Vec<String>) {
    // Another user's home (`~name`) is that user's, where this machine knows the user. A
    // name it does not know is answered where it was asked, with nothing found, as on the
    // Python Host: what is typed on a phone is not refused.
    let trimmed = asked.trim();
    let another = trimmed.strip_prefix('~');
    let another = another.filter(|rest| !rest.is_empty() && !rest.starts_with('/'));
    let theirs = match another {
        Some(rest) => {
            let (name, under) = rest
                .split_once('/')
                .map_or((rest, None), |(name, under)| (name, Some(under)));
            let known = nix::unistd::User::from_name(name).ok().flatten();
            let Some(user) = known else {
                return (trimmed.to_string(), Vec::new());
            };
            let home = user.dir.display().to_string();
            Some(under.map_or(home.clone(), |under| format!("{home}/{under}")))
        }
        None => None,
    };
    let asked = theirs.as_deref().unwrap_or(asked);
    let typed = typed_path(asked, home);
    let ends_in_slash = asked.trim().ends_with('/') && typed.is_absolute();
    let inside = ends_in_slash || typed == Path::new("/");
    // Beside it: where its last name is, and how that name begins. Read off the letters of
    // the path, as the Python Host reads them: a path that is one name is completed among
    // what is under the root, and a last name that is a dot begins nothing that is shown.
    let (base, begins) = if inside {
        (typed, String::new())
    } else {
        let written = typed.display().to_string();
        let (before, last) = written.rsplit_once('/').unwrap_or(("", &written));
        let beside = if before.is_empty() { "/" } else { before };
        (PathBuf::from(beside), last.to_lowercase())
    };
    let mut names: Vec<String> = std::fs::read_dir(&base)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| !name.starts_with('.') && name.to_lowercase().starts_with(&begins))
        .collect();
    names.sort();
    let found = names.iter().map(|name| base.join(name));
    let found = found.filter(|path| path.is_dir()).take(20);
    let found = found.map(|path| path.display().to_string()).collect();
    (base.display().to_string(), found)
}

/// The directory requested for a new turn profile. An omitted path uses the Host default.
pub fn requested_working_dir(asked: &str, home: &Path, otherwise: &Path) -> Option<PathBuf> {
    let asked = asked.trim();
    let named = match asked.strip_prefix('~') {
        _ if asked.is_empty() => return Some(otherwise.to_path_buf()),
        Some("") => home.to_path_buf(),
        Some(under) if under.starts_with('/') => home.join(under.trim_start_matches('/')),
        _ => PathBuf::from(asked),
    };
    named.is_dir().then_some(named)
}

/// Internal forks can use the Host default when an old working directory is gone.
pub fn working_dir(asked: &str, home: &Path, otherwise: &Path) -> PathBuf {
    requested_working_dir(asked, home, otherwise).unwrap_or_else(|| otherwise.to_path_buf())
}

/// The model of GPT-Live the owner named in his file (`[openai] live_model`), read once: none
/// named, or no file, is the default; another than the two there are is refused, said in one
/// line, and the default runs.
pub(super) fn live_model_of(file: Option<&toml_edit::DocumentMut>) -> &'static str {
    let named = file
        .and_then(|file| file.get("openai"))
        .and_then(|openai| openai.get("live_model"));
    let told = named.map(|named| named.as_str().unwrap_or_default());
    clarp_kernel::live_call::live_model(told).unwrap_or_else(|model| {
        eprintln!(
            "config.openai.live_model refused: not one of {}; {model} runs",
            clarp_kernel::live_call::LIVE_MODELS.join(", ")
        );
        model
    })
}

/// From which client contract an agent's live call runs on the owner's model, by the client's
/// exact name: the two the apps named, and what the owner's file says of any name (`[openai]
/// live_model_min_client`; 0 for a name is never for it), read by the one reader of such tables
/// ([`clarp_kernel::client::minimums`]), as a render spec's table is. What it refused is named
/// and that name keeps what it had; a key that differs from a built-in name only in its case is
/// taken as written and said; a value that is no table is ignored and said. Each line carries the
/// table's name, once, when the configuration is read.
pub(super) fn live_model_min_client_of(file: Option<&toml_edit::DocumentMut>) -> Vec<(String, i64)> {
    let built_in = clarp_kernel::live_call::AGENT_LIVE_MODEL_MIN_CLIENT;
    let mut minimums: Vec<(String, i64)> = built_in
        .iter()
        .map(|(name, minimum)| ((*name).to_string(), *minimum))
        .collect();
    let table = match file
        .and_then(|file| file.get("openai"))
        .and_then(|openai| openai.get(MIN_CLIENT_KEY))
        .map(toml_edit::Item::as_table_like)
    {
        None => return minimums,
        Some(Some(table)) => table,
        Some(_) => {
            min_client_said("ignored: expected a table of client = number");
            return minimums;
        }
    };
    let entries = table.iter().map(|(key, value)| (key, value.as_integer()));
    let read = clarp_kernel::client::minimums(entries, clarp_kernel::client::BUILT_IN_NAMES);
    for line in read.lines() {
        min_client_said(&line);
    }
    for (name, minimum) in read.taken {
        match minimums.iter_mut().find(|(known, _)| *known == name) {
            Some(known) => known.1 = minimum,
            None => minimums.push((name, minimum)),
        }
    }
    minimums
}

/// The owner's table of minimums for the model of an agent's live call.
const MIN_CLIENT_KEY: &str = "live_model_min_client";

/// A line of what the reading of that table says, with the table's name before it.
fn min_client_said(line: &str) {
    eprintln!("clarp-host: config.{MIN_CLIENT_KEY}: {line}");
}

/// Parses an explicit boolean environment variable value (`1`/`true`/`yes`/`on` vs
/// `0`/`false`/`no`/`off`). Empty or unrecognized values return `None`.
pub(super) fn parse_bool_env(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Reads `[intentions] auto_capture` from a parsed TOML document.
pub(super) fn intentions_auto_capture_in(file: Option<&toml_edit::DocumentMut>) -> Option<bool> {
    file.and_then(|doc| doc.get("intentions"))
        .and_then(|table| table.get("auto_capture"))
        .and_then(toml_edit::Item::as_bool)
}

/// A stand-in for a provider or an engine, given in `variable`: none where nothing is given, and
/// otherwise an address on this machine by one rule for every one of them
/// (`clarp_kernel::address::on_this_machine`), parsed as a client parses it and kept as it was
/// rebuilt from its parsed parts, never as it was given. Another is refused, naming the variable
/// and never the address: what it carries before its host may be a secret.
pub fn stand_in(variable: &str, given: &str, rule: Local) -> Result<String, String> {
    if given.is_empty() {
        return Ok(String::new());
    }
    on_this_machine(given, rule).ok_or_else(|| {
        let what = if rule.scheme == "ws" {
            "a socket on this machine (ws://127.0.0.1:PORT)"
        } else {
            "an address on this machine (http://127.0.0.1:PORT)"
        };
        format!("{variable}: {what}")
    })
}

