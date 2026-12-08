//! Driver for a single OpenCode server. Only the driver knows the server's password.
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clarp_tool_args::opencode;
use nix::sys::signal::{SigSet, Signal, kill};
use nix::unistd::Pid;
use serde_json::{Value, json};

use crate::opencode_follow as follow;
use crate::opencode_http::{Client, Result, component, port};

struct Server(Child, Arc<Mutex<Stop>>);

fn leave_stop_to_shim(stop: &Mutex<Stop>) {
    if stop
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .requested
    {
        // The abort thread ends this process by signal. In particular an idle
        // event caused by that abort must not let main return success.
        loop {
            std::thread::park();
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        // TERM lets the server close the MCP and language servers it started.
        // The observer leaves the pid waitable until the watchdog has finished.
        leave_stop_to_shim(&self.1);
        let pid = self.0.id();
        let server = Pid::from_raw(pid as i32);
        let _ = kill(server, Signal::SIGTERM);
        std::thread::scope(|scope| {
            let (ended, wait) = mpsc::channel::<()>();
            scope.spawn(move || {
                if matches!(
                    wait.recv_timeout(Duration::from_secs(5)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    let _ = kill(server, Signal::SIGKILL);
                }
            });
            let _ = super::observe_exit(pid);
            let _ = ended.send(());
        });
        let _ = self.0.wait();
        leave_stop_to_shim(&self.1);
    }
}

#[derive(Default)]
struct Stop {
    requested: bool,
    session: Option<(Client, String)>,
}

fn stop_handle() -> Result<Arc<Mutex<Stop>>> {
    let mut signals = SigSet::empty();
    signals.add(Signal::SIGUSR1);
    signals.thread_block()?;
    let stop = Arc::new(Mutex::new(Stop::default()));
    let watched = stop.clone();
    std::thread::spawn(move || {
        if signals.wait().is_ok() {
            let session = {
                let mut state = watched
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.requested = true;
                state.session.clone()
            };
            if let Some((client, path)) = session {
                let _ = client.post(&format!("{path}/abort"), None, 3);
            }
            // Ending the driver releases the outer shim's wait immediately.
            // The shim terminates the server and any other members of this group.
            let _ = kill(Pid::this(), Signal::SIGTERM);
            // If the kernel could not deliver TERM, the outer shim still owns escalation.
            loop {
                std::thread::park();
            }
        }
    });
    Ok(stop)
}

fn emit(value: &Value) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, value)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

fn serve(client: Client, request: &Value, stop: &Mutex<Stop>) -> Result<()> {
    let (sid, folder) = client.open_session(request["session"].as_str().unwrap_or_default())?;
    // A session made in another folder is run, and heard from, only there (issue 921).
    let client = match client.for_session(&folder) {
        Some(moved) => {
            eprintln!(
                "clarp-shim: OpenCode: session {sid} runs in {folder}, not in {}; the turn follows it there",
                client.directory()
            );
            moved
        }
        None => client,
    };
    emit(&json!({"type":"session", "sessionID":sid}))?;
    let session = format!("/session/{}", component(&sid));
    let stream = client.subscribe()?;
    let body = follow::body(
        request["prompt"].as_str().unwrap_or_default(),
        request["model"].as_str().unwrap_or_default(),
        request["effort"].as_str().unwrap_or_default(),
    );
    {
        let mut state = stop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.requested {
            return Err("turn stopped".into());
        }
        state.session = Some((client.clone(), session.clone()));
    }
    client.post(&format!("{session}/prompt_async"), Some(&body), 30)?;
    let mut turn = follow::Follow::new(&sid);
    loop {
        let ev = stream
            .recv_timeout(Duration::from_secs(90))
            .map_err(|_| "OpenCode server stopped before the turn finished")?;
        if turn.see(&client, &ev, &mut emit)? {
            return Ok(());
        }
    }
}

/// How long the turn's server waits before each new start after one that ended before it said
/// where it listens: two servers opening OpenCode's database at the same moment (the lane's,
/// started beside the agent's turn, and the turn's own) can find it locked, and one of them ends
/// at once (issue 908 for the lane's).
const START_AGAIN_AFTER: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(1)];

fn stop_requested(stop: &Mutex<Stop>) -> bool {
    stop.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .requested
}

/// Starts `opencode serve` behind `password`: the server, and where it listens if it said so.
fn start_server(
    binary: &str,
    password: &str,
    stop: &Arc<Mutex<Stop>>,
) -> Result<(Server, Option<u16>)> {
    let child = Command::new(binary)
        .args(["serve", "--hostname", "127.0.0.1", "--port", "0"])
        .env("OPENCODE_SERVER_PASSWORD", password)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut server = Server(child, stop.clone());
    let stdout = server.0.stdout.take().ok_or("missing server stdout")?;
    let listens = port(stdout);
    Ok((server, listens))
}

pub fn run(binary: &str) -> Result<u8> {
    let stop = stop_handle()?;
    let req: Value = serde_json::from_reader(io::stdin().lock())?;
    let mut random = [0u8; 24];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let password = STANDARD.encode(random);
    let (mut server, mut listens) = start_server(binary, &password, &stop)?;
    // A server that ended before it listened is started again before the turn falls back to
    // `opencode run`, which tells nothing of OpenCode's retries: a provider's refusal of the
    // account (a free tier's limit) would keep that turn waiting out OpenCode's retry, told
    // nothing, where the server's events end it at once (issue 923).
    for wait in START_AGAIN_AFTER {
        if listens.is_some() || stop_requested(&stop) {
            break;
        }
        drop(server);
        eprintln!(
            "clarp-shim: OpenCode: the turn's server ended before it listened; started once more"
        );
        std::thread::sleep(wait);
        (server, listens) = start_server(binary, &password, &stop)?;
    }
    if let Some(port) = listens {
        let client = Client::new(
            port,
            &password,
            std::env::current_dir()?.display().to_string(),
        );
        serve(client, &req, &stop)?;
        drop(server);
        Ok(0)
    } else {
        drop(server);
        if stop_requested(&stop) {
            return Err("turn stopped".into());
        }
        let mut args = opencode::command(
            req["session"].as_str().unwrap_or(""),
            req["model"].as_str().unwrap_or(""),
            req["effort"].as_str().unwrap_or(""),
            true,
        );
        args.push(req["prompt"].as_str().ok_or("missing prompt")?.to_owned());
        use std::os::unix::process::CommandExt;
        Err(Command::new(binary)
            .args(args)
            .stdin(Stdio::null())
            .exec()
            .into())
    }
}
