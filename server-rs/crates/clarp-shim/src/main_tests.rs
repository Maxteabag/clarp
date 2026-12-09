#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use clarp_shim::Held;
use clarp_shim::process_stat::Process;
use clarp_spool::{Entry, ShimEvent, SpoolWriter};
use nix::sys::signal::Signal;

use crate::cli::served;
use crate::control::{
    BeforeStop, Connection, Control, ENDED_WHILE_HELD, GroupMotion, Hold, StopStage, Timing,
    group_motion, hold_line, lock, state_and_group,
};
use crate::io::{HOOK_WAITS, Input, Printed, ToSpool, pump, spool_thread};

#[test]
fn a_served_driver_is_known_under_the_session_lock_too() {
    let words = |list: &[&str]| list.iter().map(|w| (*w).to_string()).collect::<Vec<_>>();
    assert!(served(
        "/s/clarp-shim",
        &words(&["opencode-turn", "opencode"])
    ));
    let locked = words(&[
        "--shared",
        "--nonblock",
        "--no-fork",
        "/run/opencode-sessions/x.lock",
        "/s/clarp-shim",
        "opencode-turn",
        "opencode",
    ]);
    assert!(served("flock", &locked));
    assert!(served("/usr/bin/flock", &locked));
    // A lock around another tool, or another program, is no served driver.
    assert!(!served(
        "flock",
        &words(&["--shared", "--nonblock", "--no-fork", "/l", "codex", "exec"])
    ));
    assert!(!served("codex", &locked));
    assert!(!served("opencode", &words(&["run", "opencode-turn"])));
}

/// A `Control` as `run` makes it, for a stand-in tool: a `sleep` in a process group of its
/// own, so that what is signalled reaches nothing else. The pipes are the test's: nothing
/// pumps them.
struct Rig {
    control: Arc<Control>,
    out: std::io::PipeWriter,
    out_read: std::io::PipeReader,
    err: std::io::PipeWriter,
    err_read: std::io::PipeReader,
    listener: UnixListener,
    socket: PathBuf,
    spool: PathBuf,
    sleeper: std::process::Child,
    dir: PathBuf,
}

fn rig(name: &str) -> Rig {
    rig_in(name, Path::new("/proc"))
}

#[cfg(test)]
fn rig_in(name: &str, proc: &Path) -> Rig {
    let dir = std::env::temp_dir().join(format!("clarp-rig-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let spool = dir.join("spool.jsonl");
    let writer = SpoolWriter::create(&spool).unwrap();
    let (to_spool, entries) = mpsc::channel();
    std::thread::spawn(move || spool_thread(writer, entries));
    let (out_read, out) = std::io::pipe().unwrap();
    let (err_read, err) = std::io::pipe().unwrap();
    let socket = dir.join("s");
    let listener = UnixListener::bind(&socket).unwrap();
    let sleeper = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let control = Arc::new(Control {
        before_stop: None,
        pid: sleeper.id(),
        stop_root: None,
        leader_exited: AtomicBool::new(false),
        stage: Mutex::default(),
        changed: Condvar::new(),
        to_spool,
        input: Arc::new(Input::closed()),
        printed: Some(Arc::new(Printed::new(
            out_read.as_fd().try_clone_to_owned().unwrap(),
        ))),
        errors: Some(Arc::new(Printed::new(
            err_read.as_fd().try_clone_to_owned().unwrap(),
        ))),
        served: false,
        proc: proc.to_path_buf(),
        hold: Mutex::default(),
        hold_changed: Condvar::new(),
        listener: Some(listener.as_fd().try_clone_to_owned().unwrap()),
        connections: Mutex::default(),
        answering: AtomicUsize::new(0),
    });
    Rig {
        control,
        out,
        out_read,
        err,
        err_read,
        listener,
        socket,
        spool,
        sleeper,
        dir,
    }
}

impl Rig {
    fn sleeper(&self) -> i32 {
        i32::try_from(self.sleeper.id()).unwrap()
    }

    fn state(&self) -> Option<char> {
        state_and_group(Path::new(&format!("/proc/{}/stat", self.sleeper()))).map(|s| s.0)
    }

    fn mark(&self, hold: Hold) {
        *lock(&self.control.hold) = hold;
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.sleeper.kill();
        let _ = self.sleeper.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn ordinary_stop_sends_no_signals_to_a_reused_tool_pid_or_group() {
    let mut rig = rig("stop-reused-tool");
    let pid = rig.sleeper();
    let control = Arc::get_mut(&mut rig.control).unwrap();
    let current = Process::read(&control.proc, pid).unwrap();
    assert_eq!(current.group, pid);
    // The live sleeper stands in for the replacement that got both numbers.
    control.stop_root = Some(Process {
        start: current.start ^ 1,
        ..current
    });
    control.before_stop = Some(BeforeStop {
        signal: Signal::SIGUSR1,
        wait: Duration::ZERO,
    });

    control.stop(0, true);
    let (done, wait) = mpsc::channel();
    control
        .to_spool
        .send(ToSpool::Now(Entry::Out("checked".into()), done))
        .unwrap();
    wait.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        clarp_spool::SpoolReader::new(&rig.spool)
            .read_from(0)
            .unwrap()
            .records
            .iter()
            .all(|record| !matches!(record.entry, Entry::Shim(ShimEvent::Stopping { .. })))
    );
    assert!(rig.sleeper.try_wait().unwrap().is_none());
}

fn connection(stream: &UnixStream) -> Arc<Connection> {
    Arc::new(Connection {
        socket: stream.as_fd().try_clone_to_owned().unwrap(),
        turn: Mutex::new(()),
        pending: AtomicBool::new(false),
        partial: AtomicUsize::new(0),
    })
}

/// What `count` says when it is given fifty milliseconds. It must say it within two seconds.
fn count(rig: &Rig, own: &Arc<Connection>) -> Option<Held> {
    let (control, own) = (rig.control.clone(), own.clone());
    let (said, answer) = mpsc::channel();
    std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_millis(50);
        let _ = said.send(control.count(&own, until));
    });
    answer
        .recv_timeout(Duration::from_secs(2))
        .expect("count ends at its bound")
}

#[test]
fn a_count_waits_for_everything_in_its_way_and_then_says_how_far_the_spool_goes() {
    let mut rig = rig("count");
    let (own, _own_peer) = UnixStream::pair().unwrap();
    let own = connection(&own);
    let record = Entry::Out("printed".into());
    rig.control.to_spool.send(ToSpool::Entry(record)).unwrap();
    let length = |rig: &Rig| std::fs::metadata(&rig.spool).unwrap().len();
    let held = count(&rig, &own).expect("nothing is in the way");
    assert_eq!(
        held.spool,
        length(&rig),
        "the record sent before is counted"
    );
    assert!(held.spool > 0);
    assert_eq!(
        (held.partial_out, held.partial_err, held.left_ms),
        (0, 0, 0)
    );

    // What waits in either pipe is in the way, until it is taken.
    rig.out.write_all(b"x").unwrap();
    assert_eq!(
        count(&rig, &own),
        None,
        "a byte in the pipe of standard output"
    );
    rig.out_read.read_exact(&mut [0]).unwrap();
    rig.err.write_all(b"x").unwrap();
    assert_eq!(
        count(&rig, &own),
        None,
        "a byte in the pipe of standard error"
    );
    rig.err_read.read_exact(&mut [0]).unwrap();
    assert!(count(&rig, &own).is_some());

    // A connection that waits to be taken is in the way; taken, it is a connection.
    let client = UnixStream::connect(&rig.socket).unwrap();
    assert_eq!(
        count(&rig, &own),
        None,
        "a connection waits in the listener"
    );
    let (taken, _) = rig.listener.accept().unwrap();
    let other = connection(&taken);
    lock(&rig.control.connections).push(other.clone());
    assert!(
        count(&rig, &own).is_some(),
        "a connection with nothing in it"
    );
    // What waits in a connection is in the way; so is a request read and not carried out.
    (&client).write_all(b"{\"op\":\"ping\"}\n").unwrap();
    assert_eq!(count(&rig, &own), None, "a request in a connection");
    let mut request = [0; 14];
    (&taken).read_exact(&mut request).unwrap();
    assert!(count(&rig, &own).is_some());
    other.pending.store(true, Ordering::SeqCst);
    assert_eq!(
        count(&rig, &own),
        None,
        "a request read and not carried out"
    );
    other.pending.store(false, Ordering::SeqCst);
    // A request begun and not whole is not waited for: its sender stands still. It is said.
    other.partial.store(4, Ordering::SeqCst);
    own.partial.store(9, Ordering::SeqCst);
    let held = count(&rig, &own).expect("a report begun is not in the way");
    assert_eq!(held.partial_reports, 1, "its own is not counted");
    other.partial.store(0, Ordering::SeqCst);
    own.partial.store(0, Ordering::SeqCst);
    assert_eq!(count(&rig, &own).unwrap().partial_reports, 0);
    // But not the connection that asks for the count.
    let own_other = other.clone();
    (&client).write_all(b"{\"op\":\"ping\"}\n").unwrap();
    assert!(
        count(&rig, &own_other).is_some(),
        "its own request is not in its way"
    );
    assert_eq!(count(&rig, &own), None);
    (&taken).read_exact(&mut request).unwrap();

    // A connection's turn is waited for: a request is being carried out under it.
    let turn = lock(&other.turn);
    let (control, own_too) = (rig.control.clone(), own.clone());
    let counting = std::thread::spawn(move || {
        control.count(&own_too, Instant::now() + Duration::from_secs(5))
    });
    std::thread::sleep(Duration::from_millis(50));
    assert!(!counting.is_finished(), "the count waits for the turn");
    rig.control
        .to_spool
        .send(ToSpool::Entry(Entry::Out("carried out".into())))
        .unwrap();
    drop(turn);
    let held = counting.join().unwrap().unwrap();
    assert_eq!(
        held.spool,
        length(&rig),
        "and counts what was carried out under it"
    );

    // A pump may have taken its chunk out of the pipe without recording it yet.
    for stream in [&rig.control.printed, &rig.control.errors] {
        let turn = lock(&stream.as_ref().unwrap().turn);
        let (control, own_too) = (rig.control.clone(), own.clone());
        let counting = std::thread::spawn(move || {
            control.count(&own_too, Instant::now() + Duration::from_secs(5))
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!counting.is_finished(), "the count waits for a pump");
        rig.control
            .to_spool
            .send(ToSpool::Entry(Entry::Out("taken by the pump".into())))
            .unwrap();
        drop(turn);
        let held = counting.join().unwrap().unwrap();
        assert_eq!(held.spool, length(&rig));
    }

    // What the pumps hold of a line that is not whole is said.
    rig.control
        .printed
        .as_ref()
        .unwrap()
        .partial
        .store(3, Ordering::SeqCst);
    rig.control
        .errors
        .as_ref()
        .unwrap()
        .partial
        .store(2, Ordering::SeqCst);
    let held = count(&rig, &own).unwrap();
    assert_eq!((held.partial_out, held.partial_err), (3, 2));
    drop(client);
    drop(rig);
}

#[test]
fn a_count_is_nothing_once_its_bound_is_past() {
    let rig = rig("count-late");
    let (own, _peer) = UnixStream::pair().unwrap();
    let own = connection(&own);
    assert_eq!(rig.control.count(&own, Instant::now()), None);
    assert!(
        rig.control
            .count(&own, Instant::now() + Duration::from_secs(1))
            .is_some()
    );
    drop(rig);
}

#[test]
fn a_count_expires_if_the_spool_writer_has_not_answered() {
    let mut rig = rig("count-no-answer");
    let (own, _peer) = UnixStream::pair().unwrap();
    let (to_spool, requests) = mpsc::channel();
    Arc::get_mut(&mut rig.control).unwrap().to_spool = to_spool;
    assert_eq!(count(&rig, &connection(&own)), None);
    assert!(matches!(requests.try_recv(), Ok(ToSpool::End(_))));
    drop(rig);
}

#[cfg(target_os = "linux")]
#[test]
fn a_count_cannot_attest_to_a_spool_with_a_failed_write() {
    let writer = SpoolWriter::open(Path::new("/dev/full")).unwrap();
    let (to_spool, requests) = mpsc::channel();
    let writing = std::thread::spawn(move || spool_thread(writer, requests));
    to_spool
        .send(ToSpool::Entry(Entry::Out("printed".into())))
        .unwrap();
    let (answer, end) = mpsc::channel();
    to_spool.send(ToSpool::End(answer)).unwrap();
    assert!(end.recv_timeout(Duration::from_secs(2)).unwrap().is_err());
    drop(to_spool);
    writing.join().unwrap();
}

#[test]
fn a_group_that_does_not_stand_still_is_let_go_at_the_bound() {
    let rig = rig("bound");
    let until = Instant::now() + Duration::from_millis(80);
    rig.mark(Hold::held(until));
    let began = Instant::now();
    let (control, said) = (rig.control.clone(), mpsc::channel());
    let answer = said.0;
    std::thread::spawn(move || {
        let _ = answer.send(control.stand_still(until, || GroupMotion::Running));
    });
    let result = said.1.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(result, Err("the tool did not stand still within the bound"));
    assert!(began.elapsed() >= Duration::from_millis(75));
    assert!(matches!(*lock(&rig.control.hold), Hold::Released));
    std::thread::sleep(Duration::from_millis(50));
    assert_ne!(rig.state(), Some('T'), "it was let go");

    // One that stands still is held at once and stays so.
    let rig2 = self::rig("still");
    rig2.mark(Hold::held(Instant::now() + Duration::from_secs(2)));
    let looked = AtomicUsize::new(0);
    let until = Instant::now() + Duration::from_secs(2);
    let still = || {
        if looked.fetch_add(1, Ordering::SeqCst) >= 2 {
            GroupMotion::Still
        } else {
            GroupMotion::Running
        }
    };
    assert_eq!(rig2.control.stand_still(until, still), Ok(()));
    assert_eq!(
        looked.load(Ordering::SeqCst),
        3,
        "looked at until it stood still"
    );
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(rig2.state(), Some('T'));
    assert!(rig2.control.let_go("by the test"));
    // Ended while it was looked at: not let go, and said.
    rig2.mark(Hold::Ended);
    let (control, said) = (rig2.control.clone(), mpsc::channel());
    let answer = said.0;
    std::thread::spawn(move || {
        let _ = answer.send(control.stand_still(until, || GroupMotion::Running));
    });
    assert_eq!(
        said.1.recv_timeout(Duration::from_secs(2)).unwrap(),
        Err(ENDED_WHILE_HELD)
    );
    assert!(matches!(*lock(&rig2.control.hold), Hold::Ended));
    drop(rig);
    drop(rig2);
}

#[test]
fn a_held_tool_is_ended_at_once_and_a_hold_under_way_says_so() {
    let mut rig = rig("ended");
    let (own, _peer) = UnixStream::pair().unwrap();
    let own = connection(&own);
    // Something waits in the pipe: the hold cannot answer before it is taken.
    rig.out.write_all(b"in the way").unwrap();
    let (control, own_too) = (rig.control.clone(), own.clone());
    let holding = std::thread::spawn(move || control.hold(2_000, &own_too));
    let sleeper = rig.sleeper();
    let stopped = || {
        state_and_group(Path::new(&format!("/proc/{sleeper}/stat"))).map(|s| s.0) == Some('T')
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    while !stopped() {
        assert!(Instant::now() < deadline, "the hold stops the tool");
        std::thread::sleep(Duration::from_millis(5));
    }
    let began = Instant::now();
    rig.control.stop(5_000, true);
    assert!(began.elapsed() < Duration::from_secs(1), "no grace");
    assert!(matches!(*lock(&rig.control.hold), Hold::Ended));
    assert!(matches!(*lock(&rig.control.stage), StopStage::Signalled));
    let status = rig.sleeper.wait().unwrap();
    assert_eq!(status.signal(), Some(9), "killed where it stood");
    rig.out_read.read_exact(&mut [0; 10]).unwrap();
    let reply = holding.join().unwrap();
    assert_eq!(
        reply.error.as_deref(),
        Some("the tool was ended while it was held")
    );
    assert_eq!(reply.held, None);
    assert!(
        !rig.control.let_go("by the test"),
        "an ended tool is not let go"
    );
    let said: Vec<Entry> = clarp_spool::SpoolReader::new(&rig.spool)
        .read_from(0)
        .unwrap()
        .records
        .into_iter()
        .map(|r| r.entry)
        .collect();
    assert_eq!(
        said,
        [Entry::Shim(ShimEvent::Stopping {
            signal: "SIGKILL".into()
        })]
    );
    drop(rig);
}

#[test]
fn a_hold_that_cannot_count_within_its_bound_lets_go_and_says_so() {
    let rig = rig("late");
    let (own, _peer) = UnixStream::pair().unwrap();
    let own = connection(&own);
    // What waits in the pipe is never taken: nothing pumps it.
    (&rig.out).write_all(b"never taken").unwrap();
    let began = Instant::now();
    let reply = rig.control.hold(60, &own);
    assert!(began.elapsed() >= Duration::from_millis(55));
    assert_eq!(
        reply.error.as_deref(),
        Some("what the tool printed could not be counted within the bound")
    );
    assert_eq!(reply.held, None);
    assert!(matches!(*lock(&rig.control.hold), Hold::Released));
    std::thread::sleep(Duration::from_millis(50));
    assert_ne!(rig.state(), Some('T'), "it was let go");
    drop(rig);
}

#[test]
fn a_hold_that_cannot_count_releases_before_its_deadline() {
    let mut rig = rig("count-writer-refused");
    let (own, _peer) = UnixStream::pair().unwrap();
    let (to_spool, requests) = mpsc::channel();
    Arc::get_mut(&mut rig.control).unwrap().to_spool = to_spool;
    let writing = std::thread::spawn(move || {
        let request = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        let ToSpool::End(answer) = request else {
            panic!("expected the hold's spool fence");
        };
        answer
            .send(Err(std::io::Error::other("the spool could not be written")))
            .unwrap();
    });

    let began = Instant::now();
    let reply = rig.control.hold(2_000, &connection(&own));
    writing.join().unwrap();
    assert!(!reply.ok);
    assert!(reply.held.is_none());
    assert!(began.elapsed() < Duration::from_secs(1));
    assert!(matches!(*lock(&rig.control.hold), Hold::Released));
}

#[test]
fn without_proc_a_hold_is_refused_and_nothing_is_signalled() {
    let rig = rig_in("noproc", Path::new("/no/such/proc"));
    let (own, _peer) = UnixStream::pair().unwrap();
    let reply = rig.control.hold(2_000, &connection(&own));
    assert_eq!(
        reply.error.as_deref(),
        Some("this system shows no processes in /proc: the tool cannot be seen to stand still")
    );
    assert_eq!(reply.held, None);
    assert!(
        matches!(*lock(&rig.control.hold), Hold::Free),
        "not the one hold"
    );
    std::thread::sleep(Duration::from_millis(50));
    assert_ne!(rig.state(), Some('T'));
    drop(rig);
}

#[test]
fn a_holds_line_says_how_long_each_step_took_and_how_it_ended() {
    assert_eq!(
        hold_line(None, "refused: the tool is gone"),
        "clarp-shim: hold still_ms=- drain_ms=- held_ms=- end=refused: the tool is gone"
    );
    let timing = Timing {
        began: Instant::now() - Duration::from_millis(250),
        still: Some(Duration::from_millis(3)),
        drained: Some(Duration::from_micros(1_900)),
    };
    let line = hold_line(Some(&timing), "let go by request");
    let held: u64 = line
        .split("held_ms=")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .unwrap()
        .parse()
        .unwrap();
    assert!((250..1_000).contains(&held), "{line}");
    assert_eq!(
        line.replace(&format!("held_ms={held}"), "held_ms=N"),
        "clarp-shim: hold still_ms=3 drain_ms=1 held_ms=N end=let go by request"
    );
    let begun = Timing {
        still: None,
        ..timing
    };
    assert!(hold_line(Some(&begun), "x").starts_with("clarp-shim: hold still_ms=- drain_ms=1 "));
}

#[test]
fn a_stat_is_read_after_the_last_bracket_of_the_name() {
    let dir = std::env::temp_dir().join(format!("clarp-stat-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let stat = dir.join("stat");
    for (line, want) in [
        ("12 (sh) S 1 777 777 0", Some(('S', 777))),
        ("12 (a) T 1 2 b) T 9 4242 4242 0", Some(('T', 4242))),
        ("12 (x y) Z 1 -1", Some(('Z', -1))),
        ("12 (sh) S 1", None),
        ("12 sh S 1 777", None),
        ("", None),
    ] {
        std::fs::write(&stat, line).unwrap();
        assert_eq!(state_and_group(&stat), want, "{line}");
    }
    assert_eq!(state_and_group(&dir.join("absent")), None);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_group_with_one_process_awake_does_not_stand_still() {
    // This test's own process group: this thread runs.
    let group = nix::unistd::getpgrp().as_raw();
    assert_eq!(
        group_motion(Path::new("/proc"), group),
        GroupMotion::Running
    );
    // A group with no process left stands still.
    assert_eq!(
        group_motion(Path::new("/proc"), i32::MAX),
        GroupMotion::Still
    );
}

#[test]
fn a_group_with_zombies_and_stopped_tasks_stands_still() {
    let proc = std::env::temp_dir().join(format!("clarp-zombie-{}", std::process::id()));
    for (pid, state) in [(12, 'Z'), (13, 'T')] {
        let process = proc.join(pid.to_string());
        let task = process.join("task").join(pid.to_string());
        std::fs::create_dir_all(&task).unwrap();
        let stat = format!("{pid} (tool) {state} 1 12 12 0");
        std::fs::write(process.join("stat"), &stat).unwrap();
        std::fs::write(task.join("stat"), &stat).unwrap();
    }
    let motion = group_motion(&proc, 12);
    std::fs::remove_dir_all(proc).unwrap();
    assert_eq!(motion, GroupMotion::Still);
}

#[test]
fn the_last_spool_record_discards_a_kill_already_queued_behind_it() {
    let file = std::env::temp_dir().join(format!("clarp-closed-spool-{}", std::process::id()));
    let writer = SpoolWriter::create(&file).unwrap();
    let (send, receive) = mpsc::channel();
    let (done, ack) = mpsc::channel();
    let term = Entry::Shim(ShimEvent::Stopping {
        signal: "SIGTERM".into(),
    });
    let end = Entry::Shim(ShimEvent::Exited {
        code: None,
        signal: Some(15),
    });
    send.send(ToSpool::Entry(term.clone())).unwrap();
    send.send(ToSpool::Last(end.clone(), done)).unwrap();
    send.send(ToSpool::Entry(Entry::Shim(ShimEvent::Stopping {
        signal: "SIGKILL".into(),
    })))
    .unwrap();
    drop(send);
    spool_thread(writer, receive);
    ack.recv().unwrap();
    let entries = clarp_spool::SpoolReader::new(&file)
        .read_from(0)
        .unwrap()
        .records
        .into_iter()
        .map(|r| r.entry)
        .collect::<Vec<_>>();
    assert_eq!(entries, [term, end]);
    std::fs::remove_file(file).unwrap();
}

fn printed() -> (Arc<Printed>, std::io::PipeReader, std::io::PipeWriter) {
    let (reader, writer) = std::io::pipe().unwrap();
    let pipe = reader.as_fd().try_clone_to_owned().unwrap();
    let printed = Arc::new(Printed::new(pipe));
    (printed, reader, writer)
}

#[test]
fn a_hooks_report_waits_for_what_was_printed_before_it() {
    let (printed, mut reader, mut writer) = printed();
    assert!(!printed.waits(false));
    // Nothing in the pipe: recorded at once.
    assert_eq!(printed.after_what_was_printed(|| 1), 1);

    writer.write_all(b"printed before the hook\n").unwrap();
    assert!(printed.waits(false));
    let recorded = Arc::new(AtomicBool::new(false));
    let hook = {
        let (printed, recorded) = (printed.clone(), recorded.clone());
        std::thread::spawn(move || {
            printed.after_what_was_printed(|| recorded.store(true, Ordering::SeqCst));
        })
    };
    std::thread::sleep(Duration::from_millis(40));
    assert!(
        !recorded.load(Ordering::SeqCst),
        "the line is still in the pipe"
    );
    // The pump takes the line, holding the turn while it does.
    {
        let _turn = printed.turn.lock().unwrap();
        let mut line = [0; 64];
        assert_eq!(reader.read(&mut line).unwrap(), 24);
        std::thread::sleep(Duration::from_millis(20));
        assert!(
            !recorded.load(Ordering::SeqCst),
            "the pump has the line in hand"
        );
    }
    hook.join().unwrap();
    assert!(recorded.load(Ordering::SeqCst));
}

#[test]
fn a_tool_that_never_stops_printing_is_not_waited_for() {
    let (printed, _reader, mut writer) = printed();
    writer.write_all(b"never taken\n").unwrap();
    let began = Instant::now();
    assert_eq!(printed.after_what_was_printed(|| 7), 7);
    assert!(began.elapsed() >= HOOK_WAITS);
    assert!(began.elapsed() < HOOK_WAITS * 8);
}

#[test]
fn output_is_recorded_a_line_at_a_time_and_what_is_left_at_the_end() {
    let (to_spool, entries) = mpsc::channel();
    let printed = b"one\ntwo\r\nthree".to_vec();
    pump(printed.as_slice(), &to_spool, Entry::Out, None, None);
    drop(to_spool);
    let lines: Vec<Entry> = entries
        .into_iter()
        .filter_map(|message| match message {
            ToSpool::Entry(entry) => Some(entry),
            _ => None,
        })
        .collect();
    assert_eq!(
        lines,
        [
            Entry::Out("one".to_string()),
            Entry::Out("two".to_string()),
            Entry::Out("three".to_string())
        ]
    );
}
