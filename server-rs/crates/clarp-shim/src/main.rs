//! `clarp-shim`: owns one tool process for as long as it lives.
//!
//!     clarp-shim --spool FILE --socket PATH [--cwd DIR] [--stdin-file FILE] [--stdin-until TYPE] [--prompt-as-file] -- PROGRAM [ARGS...]
//!
//! It makes the turn's spool, starts PROGRAM in its own process group, appends every line it
//! prints to the spool, listens on the socket for the server's few requests, and when the program
//! is gone writes how it went and exits with the same code. It knows nothing about any tool: the
//! lines are opaque except for an optional record type that closes stdin. It never exits before
//! the program does, and it does not care whether a server is there.
//!
//! The order of the first steps is what makes a turn start at most once:
//!
//! 1. The spool is created, and creating it fails when it is already there. Of two shims started
//!    for the same turn, one gets the turn and the other leaves without starting anything.
//! 2. The program is started, and "spawned" is written to the spool and made durable.
//! 3. Only then is the program given the message on its standard input, and the shim prints
//!    `ready` on its own standard output for whoever started it.
//!
//! A spool that says "spawned" belongs to a turn that must never be started again. A spool that
//! does not belongs to a turn whose program was never given anything to do.

mod agy_acp;
mod claude_lane_runtime;
mod cli;
mod codex_lane_runtime;
mod codex_lane_turns;
mod control;
mod io;
mod lane_login;
mod lane_memory;
mod lane_own;
mod lane_socket;
#[cfg(test)]
mod main_tests;
mod muse_lane_runtime;
mod opencode;
mod opencode_follow;
mod opencode_http;
mod opencode_lane_runtime;
mod stop_tree;
mod tool_child;

use std::io::{ErrorKind, Write};
use std::os::fd::AsFd;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use clarp_shim::process_stat::Process;
use clarp_shim::{EXIT_NOT_STARTED, EXIT_TURN_TAKEN, SOCKET_ENV};
use clarp_spool::{Entry, Record, ShimEvent, SpoolWriter};
use nix::errno::Errno;
use nix::sys::signal::{SigSet, Signal};
#[cfg(target_os = "linux")]
use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
#[cfg(not(target_os = "linux"))]
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{Pid, setsid};

use crate::cli::{Args, background_hook, parse, served};
use crate::control::{BeforeStop, Control, LAST_ANSWERS, StopStage, accept, listen};
pub(crate) use crate::io::now_ms;
use crate::io::{Input, Printed, ToSpool, pump, spool_thread, stdin_thread, write};

/// How long a tool gets to end by itself when the shim is told to go.
const GRACE_ON_SIGNAL_MS: u64 = 5_000;

/// Name the owner of streaming input on this boot before releasing the first prompt.
fn streaming_owner(tool_pid: u32, cwd: Option<&Path>) -> Option<ShimEvent> {
    let shim_pid = std::process::id();
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let fields = |pid| {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut parts = stat.rsplit_once(')')?.1.split_whitespace();
        let group = parts.nth(2)?.parse::<u32>().ok()?;
        let session = parts.next()?.parse::<u32>().ok()?;
        Some((group, session, parts.nth(15)?.parse::<u64>().ok()?))
    };
    let (group, session, tool) = fields(tool_pid)?;
    let (_, shim_session, shim) = fields(shim_pid)?;
    if group != tool_pid || session != shim_pid || shim_session != shim_pid {
        return None;
    }
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude")))?;
    let projects = if config.is_absolute() {
        config
    } else {
        let base = cwd
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())?;
        base.join(config)
    }
    .join("projects");
    Some(ShimEvent::InputOpen {
        shim_pid,
        shim_start: format!("{}:{shim}", boot.trim()),
        tool_pid,
        tool_start: format!("{}:{tool}", boot.trim()),
        group,
        projects,
    })
}

/// Observe an exited child, keeping its pid reserved until its owner reaps it.
fn observe_exit(pid: u32) -> Result<std::process::ExitStatus, String> {
    loop {
        #[cfg(target_os = "linux")]
        let res = waitid(
            Id::Pid(Pid::from_raw(pid as i32)),
            WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT,
        );
        #[cfg(not(target_os = "linux"))]
        let res = waitpid(Pid::from_raw(pid as i32), Some(WaitPidFlag::empty()));
        match res {
            Ok(WaitStatus::Exited(_, code)) => {
                return Ok(std::process::ExitStatus::from_raw(code << 8));
            }
            Ok(WaitStatus::Signaled(_, signal, core)) => {
                return Ok(std::process::ExitStatus::from_raw(
                    signal as i32 | if core { 128 } else { 0 },
                ));
            }
            Ok(_) | Err(Errno::EINTR) => continue,
            Err(e) => return Err(format!("observing child {pid}: {e}")),
        }
    }
}

fn run(args: Args) -> Result<u8, String> {
    // A session of its own: what happens to the server's terminal or process group does not
    // reach a running turn.
    let _ = setsid();
    let mut writer = match SpoolWriter::create(&args.spool) {
        Ok(writer) => writer,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            eprintln!(
                "clarp-shim: {} is already there: another shim has this turn",
                args.spool.display()
            );
            return Ok(EXIT_TURN_TAKEN);
        }
        Err(error) => return Err(format!("{}: {error}", args.spool.display())),
    };
    // From here on the turn is this shim's, and whatever goes wrong is said in the spool.
    if let Some(id) = args.named_session {
        let entry = Entry::Shim(ShimEvent::Session { id });
        writer
            .append(&Record { t: now_ms(), entry })
            .and_then(|()| writer.sync())
            .map_err(|error| format!("cannot record the assigned session: {error}"))?;
    }
    let mut not_started = |error: String| -> Result<u8, String> {
        write(
            &mut writer,
            Entry::Shim(ShimEvent::SpawnFailed { error }),
            true,
        );
        let _ = std::fs::remove_file(&args.socket);
        Ok(EXIT_NOT_STARTED)
    };
    // The actor already wrote the turn's input into its private file. A tool
    // which needs a seekable prompt file opens it by path until the turn ends.
    let prompt_path = if args.prompt_as_file {
        let Some(path) = args.stdin_file.as_ref() else {
            return not_started("--prompt-as-file requires --stdin-file".into());
        };
        Some(path)
    } else {
        None
    };
    let message = match args
        .stdin_file
        .as_ref()
        .filter(|_| !args.prompt_as_file)
        .map(std::fs::read)
        .transpose()
    {
        Ok(message) => message,
        Err(error) => return not_started(format!("the message could not be read: {error}")),
    };
    let listener = match listen(&args.socket) {
        Ok(listener) => listener,
        Err(error) => return not_started(format!("{}: {error}", args.socket.display())),
    };
    let mut command = Command::new(&args.program);
    command
        .args(&args.program_args)
        .args(prompt_path)
        .stdin(if args.prompt_as_file {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .env(SOCKET_ENV, &args.socket);
    if let Some(cwd) = &args.cwd {
        // `PWD` goes with the folder: a tool that takes its folder from `PWD` before the
        // process's own (`opencode run` does) would otherwise work in the Host's folder, and
        // an OpenCode session made there is one the agent's lane never hears from (#915).
        command.current_dir(cwd).env("PWD", cwd);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            // The folder the tool was to run in went after the Host looked: said as the Host
            // says it, not as the program's error, so that the turn ends at once.
            if let Some(gone) = args.cwd.as_deref().and_then(clarp_spool::folder_gone) {
                return not_started(gone);
            }
            return not_started(format!("{}: {error}", args.program));
        }
    };
    let pid = child.id();
    let proc = PathBuf::from("/proc");
    // Capture the original child before any wait can reap it.
    let stop_root = if cfg!(target_os = "linux") {
        Process::read(&proc, pid as i32).filter(|root| root.parent == Pid::this().as_raw())
    } else {
        None
    };

    // The tool was started with the signals as they were. From here this thread, and every
    // thread it starts, leaves them to the one thread that waits for them: a shim that is told
    // to go ends its tool first and says so in the spool.
    let mut signals = SigSet::empty();
    signals.add(Signal::SIGTERM);
    signals.add(Signal::SIGINT);
    signals.add(Signal::SIGHUP);
    let signals_blocked = signals.thread_block().is_ok();

    let (to_spool, spool_entries) = mpsc::channel();
    std::thread::spawn(move || spool_thread(writer, spool_entries));
    let record_now = |entry: Entry| {
        let (done, wait) = mpsc::channel();
        if to_spool.send(ToSpool::Now(entry, done)).is_ok() {
            let _ = wait.recv();
        }
    };
    record_now(Entry::Shim(ShimEvent::Spawned { pid }));
    if args.stdin_until.is_some()
        && let Some(owner) = streaming_owner(pid, args.cwd.as_deref())
    {
        record_now(Entry::Shim(owner));
    }
    // Whoever started this shim may wait for this line: the turn is taken, the tool is up and
    // the socket answers. A shim that ends without saying it never had the turn, or said why
    // in the spool.
    {
        let mut out = std::io::stdout();
        let _ = out.write_all(b"ready\n").and_then(|()| out.flush());
    }

    let (to_stdin, stdin_requests) = mpsc::channel();
    let input = Arc::new(Input::open(to_stdin));
    if let Some(stdin) = child.stdin.take() {
        std::thread::spawn(move || stdin_thread(stdin, stdin_requests));
    }
    if let Some(message) = message {
        input.send(message, None);
        if args.stdin_until.is_none() {
            input.close();
        }
    }
    let mut pumps = Vec::new();
    let mut printed = None;
    if let Some(stdout) = child.stdout.take() {
        // A second name for the pipe's reading end, to ask whether something waits in it.
        // Without one the output is recorded as before, and a hook where it arrives.
        printed = stdout
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .map(|pipe| Arc::new(Printed::new(pipe)));
        let (to_spool, printed) = (to_spool.clone(), printed.clone());
        let input = input.clone();
        let stdin_until = args.stdin_until;
        pumps.push(std::thread::spawn(move || {
            let close = stdin_until.as_deref().map(|kind| (input.as_ref(), kind));
            pump(stdout, &to_spool, Entry::Out, printed.as_deref(), close);
        }));
    }
    let mut errors = None;
    if let Some(stderr) = child.stderr.take() {
        errors = stderr
            .as_fd()
            .try_clone_to_owned()
            .ok()
            .map(|pipe| Arc::new(Printed::new(pipe)));
        let (to_spool, errors) = (to_spool.clone(), errors.clone());
        pumps.push(std::thread::spawn(move || {
            pump(stderr, &to_spool, Entry::Err, errors.as_deref(), None);
        }));
    }
    let control = Arc::new(Control {
        before_stop: args
            .before_stop
            .map(|(signal, wait)| BeforeStop { signal, wait }),
        pid,
        stop_root,
        leader_exited: AtomicBool::new(false),
        stage: Mutex::default(),
        changed: Condvar::new(),
        to_spool: to_spool.clone(),
        input,
        printed,
        errors,
        served: served(&args.program, &args.program_args),
        proc,
        hold: Mutex::default(),
        hold_changed: Condvar::new(),
        listener: listener
            .set_nonblocking(true)
            .and_then(|()| listener.as_fd().try_clone_to_owned())
            .ok(),
        connections: Mutex::default(),
        answering: AtomicUsize::new(0),
    });
    if signals_blocked {
        let control = control.clone();
        std::thread::spawn(move || {
            // The Host stops a turn through the socket, never by a signal: one that comes is
            // from outside, and the spool says which before the stop's own records (issue 829).
            let mut told = false;
            while let Ok(signal) = signals.wait() {
                if !told {
                    told = true;
                    control.outside(signal);
                }
                control.stop(GRACE_ON_SIGNAL_MS, false);
            }
        });
    }
    let listener_control = control.clone();
    std::thread::spawn(move || accept(&listener, &listener_control));

    let observed = observe_exit(pid)?;
    {
        let _stage = control.stage.lock().unwrap_or_else(PoisonError::into_inner);
        control.leader_exited.store(true, Ordering::SeqCst);
        control.changed.notify_all();
    }
    // A descendant can keep a pipe open after the leader has gone. Stop still
    // owns the group until we have drained both pipes and committed Exited.
    for pump in pumps {
        let _ = pump.join();
    }
    let mut stage = control.stage.lock().unwrap_or_else(PoisonError::into_inner);
    let (done, wait) = mpsc::channel();
    let entry = Entry::Shim(ShimEvent::Exited {
        code: observed.code(),
        signal: observed.signal(),
    });
    if to_spool.send(ToSpool::Last(entry, done)).is_ok() {
        let _ = wait.recv();
    }
    let _ = std::fs::remove_file(&args.socket);
    if matches!(*stage, StopStage::Ready) {
        *stage = StopStage::Finished;
    }
    drop(
        control
            .changed
            .wait_while(stage, |s| matches!(s, StopStage::Asked))
            .unwrap_or_else(PoisonError::into_inner),
    );
    // A tool killed from outside while it was held may leave a process of its group that holds
    // neither pipe. It is let go now, while the group's number is still the tool's: once the
    // shim is gone nothing would ever let it go.
    control.let_go("let go when the tool ended");
    // The socket is gone, so no request comes after these; the tool is not reaped yet, so its
    // number names nothing else while they are answered.
    control.answer_the_last(LAST_ANSWERS);
    child
        .wait()
        .map_err(|e| format!("reaping {}: {e}", args.program))?;
    Ok(observed
        .code()
        .and_then(|c| u8::try_from(c).ok())
        .unwrap_or(1))
}

fn main() -> ExitCode {
    let mut argv = std::env::args().skip(1).peekable();
    if argv
        .peek()
        .is_some_and(|word| word == "claude-background-hook")
    {
        argv.next();
        background_hook(argv.next());
        return ExitCode::SUCCESS;
    }
    if argv.peek().is_some_and(|word| word == tool_child::MODE) {
        argv.next();
        return tool_child::run(argv);
    }
    if argv.peek().is_some_and(|word| word == "codex-goal-lane") {
        argv.next();
        return match codex_lane_runtime::from_args(argv) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("clarp-shim: Codex goal lane: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.peek().is_some_and(|word| word == "claude-lane") {
        argv.next();
        return match claude_lane_runtime::from_args(argv) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("clarp-shim: Claude lane: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.peek().is_some_and(|word| word == "muse-lane") {
        argv.next();
        return match muse_lane_runtime::from_args(argv) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("clarp-shim: Muse lane: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.peek().is_some_and(|word| word == "opencode-lane") {
        argv.next();
        return match opencode_lane_runtime::from_args(argv) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("clarp-shim: OpenCode lane: {error}");
                ExitCode::FAILURE
            }
        };
    }
    if argv.peek().is_some_and(|word| word == "opencode-turn") {
        argv.next();
        return match opencode::run(&argv.next().unwrap_or_else(|| "opencode".into())) {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    if argv
        .peek()
        .is_some_and(|word| word == clarp_acp::agy::DRIVER)
    {
        argv.next();
        let program = argv.next().unwrap_or_else(|| "agy".into());
        let read_only = match argv.next().as_deref() {
            None => false,
            Some(clarp_acp::agy::READ_ONLY) => true,
            Some(flag) => {
                eprintln!("clarp-shim: unknown Antigravity ACP option {flag}");
                return ExitCode::from(2);
            }
        };
        return match agy_acp::run(&program, read_only) {
            Ok(code) => ExitCode::from(code),
            Err(error) => {
                eprintln!("clarp-shim: Antigravity over ACP: {error}");
                ExitCode::FAILURE
            }
        };
    }
    match parse(argv).and_then(run) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("clarp-shim: {error}");
            eprintln!(
                "usage: clarp-shim --spool FILE --socket PATH [--cwd DIR] [--stdin-file FILE] [--stdin-until TYPE] [--prompt-as-file] -- PROGRAM [ARGS...]"
            );
            ExitCode::from(2)
        }
    }
}
