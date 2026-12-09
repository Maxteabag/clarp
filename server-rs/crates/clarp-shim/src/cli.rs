//! Command-line parsing, served-driver detection, and advisory background hook entrypoint for
//! `clarp-shim`.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nix::sys::signal::Signal;

/// The drivers a served tool is run through: the shim's own program, with one of these words
/// first.
const SERVED: [&str; 2] = ["opencode-turn", clarp_acp::agy::DRIVER];

/// Whether the tool is run through one of the shim's own drivers ([`SERVED`]): its first word,
/// or the program's first word under the `flock --shared --nonblock --no-fork LOCK` an OpenCode
/// turn's session lock puts before it (issue 763).
pub(crate) fn served(program: &str, args: &[String]) -> bool {
    let first = if Path::new(program)
        .file_name()
        .is_some_and(|name| name == "flock")
        && args
            .get(..3)
            .is_some_and(|flags| flags == ["--shared", "--nonblock", "--no-fork"])
    {
        args.get(5)
    } else {
        args.first()
    };
    first.is_some_and(|word| SERVED.contains(&word.as_str()))
}

pub(crate) struct Args {
    pub(crate) before_stop: Option<(Signal, Duration)>,
    pub(crate) spool: PathBuf,
    pub(crate) socket: PathBuf,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) stdin_file: Option<PathBuf>,
    pub(crate) stdin_until: Option<String>,
    pub(crate) prompt_as_file: bool,
    pub(crate) named_session: Option<String>,
    pub(crate) program: String,
    pub(crate) program_args: Vec<String>,
}

pub(crate) fn parse(mut argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut before_stop = None;
    let (mut spool, mut socket, mut cwd, mut stdin_file) = (None, None, None, None);
    let mut named_session = None;
    let mut stdin_until = None;
    let mut prompt_as_file = false;
    loop {
        match argv.next().as_deref() {
            Some("--before-stop") => {
                let signal = argv
                    .next()
                    .ok_or("missing direct child signal")?
                    .parse()
                    .map_err(|_| "invalid direct child signal")?;
                let ms: u64 = argv
                    .next()
                    .ok_or("missing stop wait")?
                    .parse()
                    .map_err(|_| "invalid stop wait")?;
                before_stop = Some((signal, Duration::from_millis(ms)));
            }
            Some("--spool") => spool = argv.next().map(PathBuf::from),
            Some("--socket") => socket = argv.next().map(PathBuf::from),
            Some("--named-session") => {
                named_session = Some(argv.next().ok_or("missing session id")?)
            }
            Some("--cwd") => cwd = argv.next().map(PathBuf::from),
            Some("--prompt-as-file") => prompt_as_file = true,
            Some("--stdin-file") => stdin_file = argv.next().map(PathBuf::from),
            Some("--stdin-until") => {
                stdin_until = Some(argv.next().ok_or("missing stdin closing record type")?)
            }
            Some("--") => break,
            Some(other) => return Err(format!("unknown argument {other}")),
            None => return Err("missing -- PROGRAM".to_string()),
        }
    }
    let program = argv.next().ok_or("missing PROGRAM after --")?;
    Ok(Args {
        before_stop,
        spool: spool.ok_or("missing --spool FILE")?,
        socket: socket.ok_or("missing --socket PATH")?,
        cwd,
        stdin_file,
        stdin_until,
        prompt_as_file,
        named_session,
        program,
        program_args: argv.collect(),
    })
}

/// A hook is advisory. Invalid or oversized input produces no response.
pub(crate) fn background_hook(agent: Option<String>) {
    const MAX_INPUT: u64 = 64 * 1024;
    let Some(agent) = agent else {
        return;
    };
    let mut bytes = Vec::new();
    if std::io::stdin()
        .lock()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut bytes)
        .is_err()
        || bytes.len() as u64 > MAX_INPUT
    {
        return;
    }
    let Ok(payload) = serde_json::from_slice(&bytes) else {
        return;
    };
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    // A turn of its own process names its turn in its environment; a kept process (a lane)
    // keeps the running turn's in a file, and the process outlives the turn.
    let told = if set("CLARP_PROVIDER_TURN") {
        Some(clarp_provider_hook::TURN_CONTEXT)
    } else if std::env::var_os("CLARP_PROVIDER_TURN_FILE")
        .and_then(|file| std::fs::read_to_string(file).ok())
        .is_some_and(|token| !token.trim().is_empty())
    {
        Some(clarp_provider_hook::LANE_TURN_CONTEXT)
    } else {
        None
    };
    if let Some(reply) = clarp_provider_hook::background_hook_told(&agent, told, &payload) {
        let _ = serde_json::to_writer(std::io::stdout().lock(), &reply);
    }
}
