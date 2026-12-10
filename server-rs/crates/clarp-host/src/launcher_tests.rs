use clarp_kernel::turn::TurnId;

use super::*;

fn order() -> ShimOrder {
    ShimOrder {
        opening: None,
        named_session: None,
        model: None,
        effort: None,
        prompt_as_file: false,
        streams_input: false,
        before_stop: None,
        turn: TurnId(7),
        attempt: 1,
        spool: PathBuf::from("/data/agents/a1/spool/7.jsonl"),
        socket: PathBuf::from("/run/a1-7.sock"),
        stdin_file: PathBuf::from("/data/agents/a1/spool/7.stdin"),
        cwd: PathBuf::from("/work"),
        program: "claude".to_string(),
        args: vec!["-p".to_string()],
        env: vec![("CLAUDE_PWA_SESSION".to_string(), "maximus".to_string())],
    }
}

fn words(command: &Command) -> Vec<String> {
    std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|word| word.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn a_turn_that_takes_more_messages_keeps_its_input_open_until_its_first_result() {
    let direct = Launcher::by_name("direct", PathBuf::from("/bin/clarp-shim")).unwrap();
    let mut order = order();
    order.program = "clarp-shim".into();
    order.args = vec!["agy-acp-turn".into(), "agy".into()];
    order.streams_input = true;
    let given = words(&direct.command(&order));
    let at = given
        .iter()
        .position(|word| word == "--stdin-until")
        .unwrap();
    assert_eq!(given[at + 1], "result");
    assert!(at < given.iter().position(|word| word == "--").unwrap());
    order.streams_input = false;
    let given = words(&direct.command(&order));
    assert!(!given.iter().any(|word| word == "--stdin-until"));
}

#[test]
fn a_shim_is_started_with_everything_its_turn_needs() {
    let direct = Launcher::by_name("direct", PathBuf::from("/bin/clarp-shim")).unwrap();
    assert_eq!(
        words(&direct.command(&order())),
        vec![
            "/bin/clarp-shim",
            "--spool",
            "/data/agents/a1/spool/7.jsonl",
            "--socket",
            "/run/a1-7.sock",
            "--cwd",
            "/work",
            "--stdin-file",
            "/data/agents/a1/spool/7.stdin",
            "--",
            "claude",
            "-p"
        ]
    );
    let command = direct.command(&order());
    let given: Vec<_> = command
        .get_envs()
        .filter(|(_, value)| value.is_some())
        .collect();
    let configured = crate::child_environment()
        .iter()
        .filter(|(_, value)| value.is_some())
        .count();
    assert_eq!(
        given.len(),
        configured + 1,
        "the agent and its Host settings"
    );
}

#[test]
fn a_shim_is_never_given_the_hosts_own_secrets() {
    assert!(crate::OWN_SECRETS.contains(&"CLARP_HOST_TOKEN"));
    assert!(crate::OWN_SECRETS.contains(&"CLARP_PUSH_CREDENTIAL"));
    for launcher in ["direct", "systemd"] {
        let command = Launcher::by_name(launcher, PathBuf::from("/bin/clarp-shim"))
            .unwrap()
            .command(&order());
        // Taken out of what the shim inherits, whatever the Host's environment holds.
        let removed: Vec<String> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        for secret in crate::OWN_SECRETS {
            assert!(
                removed.iter().any(|key| key == secret),
                "{launcher}: {secret}"
            );
        }
    }
}

#[test]
fn a_shim_uses_its_own_turn_identity_and_inherits_provider_settings() {
    // Supply a foreign parent to this test in a separate process so other
    // tests can launch concurrently with their own environment.
    const HERE: &str =
        "launcher::tests::a_shim_uses_its_own_turn_identity_and_inherits_provider_settings";
    if std::env::var_os("FIXTURE_LAUNCH_PARENT").is_none() {
        let status = Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .args(["--exact", HERE])
            .env("FIXTURE_LAUNCH_PARENT", "1")
            .env("CLARP_BACKGROUND_ORIGIN", "foreign-origin")
            .env("CLARP_SESSION", "foreign-session")
            .env("CLARP_PROVIDER_TURN", "foreign-turn")
            .env("CLAUDE_PWA_SESSION", "foreign-session")
            .env("CLARP_AGY_MANAGED_TURN", "foreign-agy")
            .env("CLARP_BACKGROUND_WORKER_PID", "1111")
            .env("CLAUDE_CODE_SESSION_ID", "foreign-claude")
            .env("CLARP_CODE_ROOT", "/fixture/foreign-code")
            .env("CLAUDE_PWA_DB", "/fixture/foreign-db")
            .env("CLAUDE_PWA_LOG_DIR", "/fixture/foreign-logs")
            .env("CLARP_CACHE_DIR", "/fixture/foreign-cache")
            .env("CLARP_DATA_DIR", "/fixture/foreign-data")
            .env("CLAUDE_PWA_CONFIG", "/fixture/host.toml")
            .env("CLARP_CONFIG_DIR", "/fixture/config")
            .env("CLARP_SHARE_DIR", "/fixture/share")
            .env("CLARP_QA_PROVIDER_ROOT", "/fixture/provider")
            .env("CLAUDE_PWA_EXTRA", "fixture-setting")
            .env(clarp_backend::MANAGED_CLAUDE_ENV, "foreign-marker")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    for mode in ["direct", "systemd"] {
        let launcher = Launcher::by_name(mode, "/bin/clarp-shim".into()).unwrap();
        let mut turn = order();
        turn.env = vec![
            ("CLAUDE_PWA_SESSION".into(), "fixture".into()),
            ("CLARP_SESSION".into(), "fixture".into()),
            ("CLARP_PROVIDER_TURN".into(), "own-token".into()),
        ];
        for claude in [false, true] {
            if claude {
                turn.env
                    .push((clarp_backend::MANAGED_CLAUDE_ENV.into(), "1".into()));
            }
            let command = launcher.command(&turn);
            let env: std::collections::BTreeMap<_, _> = command.get_envs().collect();
            let value = |key: &str| env.get(std::ffi::OsStr::new(key)).copied();
            for removed in [
                "CLARP_BACKGROUND_ORIGIN",
                "CLARP_AGY_MANAGED_TURN",
                "CLARP_BACKGROUND_WORKER_PID",
                "CLAUDE_CODE_SESSION_ID",
                "CLARP_CODE_ROOT",
                "CLAUDE_PWA_DB",
                "CLAUDE_PWA_LOG_DIR",
                "CLARP_CACHE_DIR",
                "CLARP_DATA_DIR",
            ] {
                assert_eq!(value(removed), Some(None));
            }
            // Each configured store value is explicitly in the launch order.
            for (key, path) in [
                ("CLAUDE_PWA_CONFIG", "/fixture/host.toml"),
                ("CLARP_CONFIG_DIR", "/fixture/config"),
                ("CLARP_SHARE_DIR", "/fixture/share"),
            ] {
                assert_eq!(value(key), Some(Some(std::ffi::OsStr::new(path))));
            }
            for inherited in ["CLARP_QA_PROVIDER_ROOT", "CLAUDE_PWA_EXTRA"] {
                assert_eq!(value(inherited), None);
            }
            assert_eq!(
                value(clarp_backend::MANAGED_CLAUDE_ENV),
                Some(claude.then_some(std::ffi::OsStr::new("1")))
            );
            for (key, want) in [
                ("CLARP_SESSION", "fixture"),
                ("CLAUDE_PWA_SESSION", "fixture"),
                ("CLARP_PROVIDER_TURN", "own-token"),
            ] {
                assert_eq!(value(key), Some(Some(std::ffi::OsStr::new(want))));
            }
        }
    }
}

#[test]
fn under_systemd_a_shim_gets_a_scope_of_its_own_with_a_name_of_its_own() {
    let systemd = Launcher::by_name("systemd", PathBuf::from("/bin/clarp-shim")).unwrap();
    let first = words(&systemd.command(&order()));
    let second = words(&systemd.command(&order()));
    assert_eq!(
        &first[..7],
        [
            "systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--expand-environment=no",
            "--unit"
        ],
        "and what the tool is given is not systemd's to rewrite"
    );
    assert!(first[7].starts_with("clarp-turn-7-"));
    assert_ne!(
        first[7], second[7],
        "two launches for one turn do not collide"
    );
    assert_eq!(&first[8..10], ["--", "/bin/clarp-shim"]);
    assert!(Launcher::by_name("docker", PathBuf::new()).is_none());
}

#[test]
fn a_shim_that_is_not_there_is_gone_and_a_stop_to_it_is_nothing() {
    let told = std::sync::Mutex::new(Vec::new());
    follow(Path::new("/nonexistent/clarp.sock"), &|what| {
        told.lock().unwrap().push(what);
    });
    assert_eq!(*told.lock().unwrap(), vec![Told::SpoolChanged, Told::Gone]);
    stop(Path::new("/nonexistent/clarp.sock"), 1_000);

    let missing =
        Launcher::by_name("direct", PathBuf::from("/nonexistent/clarp-shim")).unwrap();
    let mut order = order();
    order.socket = std::env::temp_dir().join("clarp-host-launcher-test/none.sock");
    assert!(matches!(
        missing.launch(&order, &Starting::default()),
        Launched::NoShim(_)
    ));
}

/// A stand-in for the shim, for the tests of a Stop that comes while a shim starts. It
/// notes in its place that it was started, takes `delay` seconds before it listens, and
/// either leaves with `exit` or says it is ready and notes every request it is given for
/// a second and a half after the last one.
struct StandIn {
    dir: PathBuf,
    launcher: Launcher,
    order: ShimOrder,
}

impl StandIn {
    fn new(name: &str, delay: f32, exit: Option<u8>) -> Self {
        let dir =
            std::env::temp_dir().join(format!("clarp-launcher-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let python = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|path| path.join("python3"))
            .find(|path| path.is_file())
            .expect("python3 for the stand-in shim");
        let leave = exit.map_or(String::new(), |code| format!("sys.exit({code})"));
        let script = r#"#!@python@
import os, socket, sys, time
at = sys.argv[sys.argv.index("--socket") + 1]
here = os.path.dirname(at)
open(os.path.join(here, "started"), "a").write("started\n")
time.sleep(@delay@)
@leave@
server = socket.socket(socket.AF_UNIX)
server.bind(at)
server.listen(8)
print("ready", flush=True)
server.settimeout(1.5)
try:
    while True:
        peer, _ = server.accept()
        line = peer.makefile().readline()
        open(os.path.join(here, "asked"), "a").write(line)
        peer.sendall(b'{"ok": true}\n')
        peer.close()
except socket.timeout:
    pass
"#
        .replace("@python@", &python.display().to_string())
        .replace("@delay@", &delay.to_string())
        .replace("@leave@", &leave);
        let shim = dir.join("stand-in");
        std::fs::write(&shim, script).unwrap();
        std::fs::set_permissions(&shim, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let mut order = order();
        order.socket = dir.join("turn.sock");
        order.spool = dir.join("turn.jsonl");
        order.stdin_file = dir.join("turn.stdin");
        order.cwd = dir.clone();
        Self {
            launcher: Launcher::by_name("direct", shim).unwrap(),
            dir,
            order,
        }
    }

    fn read(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.dir.join(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Launches in the background, and waits until the stand-in has been started.
    fn launch_in_background(&self, starting: &Starting) -> std::thread::JoinHandle<Launched> {
        let (launcher, order, starting) =
            (self.launcher.clone(), self.order.clone(), starting.clone());
        let launch = std::thread::spawn(move || launcher.launch(&order, &starting));
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while self.read("started").is_empty() {
            assert!(
                std::time::Instant::now() < deadline,
                "the stand-in never started"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        launch
    }
}

impl Drop for StandIn {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_turn_stopped_before_its_shim_is_started_starts_nothing() {
    let stand_in = StandIn::new("first", 0.0, None);
    let starting = Starting::default();
    assert!(starting.stop(1_000), "the launch carries the Stop out");
    assert!(matches!(
        stand_in.launcher.launch(&stand_in.order, &starting),
        Launched::Stopped
    ));
    assert!(stand_in.read("started").is_empty(), "nothing was started");
    let told = Mutex::new(Vec::new());
    stand_in
        .launcher
        .launch_and_follow(&stand_in.order, &starting, &|what| {
            told.lock().unwrap().push(what);
        });
    assert_eq!(
        *told.lock().unwrap(),
        vec![Told::Gone],
        "the turn is gone at once"
    );
    assert!(stand_in.read("started").is_empty());
    assert!(
        !starting.stop(1_000),
        "over: a later Stop is for the socket"
    );
}

#[test]
fn stops_that_come_while_the_shim_starts_reach_it_once_when_it_is_ready() {
    let stand_in = StandIn::new("starting", 2.0, None);
    let starting = Starting::default();
    let launch = stand_in.launch_in_background(&starting);
    assert!(starting.stop(4_321));
    assert!(starting.stop(1_234), "a second Stop is the first one's");
    let Launched::Ready(mut child) = launch.join().unwrap() else {
        panic!("the stand-in was to say it is ready");
    };
    assert!(child.wait().unwrap().success());
    let asked = stand_in.read("asked");
    assert_eq!(asked.len(), 1, "told once: {asked:?}");
    let asked: serde_json::Value = serde_json::from_str(&asked[0]).unwrap();
    assert_eq!(asked["grace_ms"], 4_321, "{asked}");
    assert!(
        !starting.stop(1_000),
        "started: a later Stop is for the socket"
    );
}

#[test]
fn a_launch_that_comes_to_nothing_drops_its_stop_and_no_later_launch_is_stopped_by_it() {
    let failing = StandIn::new("failing", 2.0, Some(3));
    let starting = Starting::default();
    let launch = failing.launch_in_background(&starting);
    assert!(starting.stop(1_000));
    assert!(matches!(launch.join().unwrap(), Launched::Failed(_)));
    assert!(!starting.stop(1_000), "the launch is over");
    drop(starting);
    // The next launch at the same socket begins anew, and nobody stops it.
    let again = StandIn::new("after-failing", 0.0, None);
    let mut launches = Launches::default();
    let next = launches.begin(TurnId(7), &again.order.socket);
    let Launched::Ready(mut child) = again.launcher.launch(&again.order, &next) else {
        panic!("the stand-in was to say it is ready");
    };
    assert!(child.wait().unwrap().success());
    assert!(again.read("asked").is_empty(), "nothing asked it to stop");
}

#[test]
fn a_launch_that_finds_its_turn_taken_follows_the_shim_that_took_it_once_it_listens() {
    // The shim that took the turn made its spool, and listens two seconds later (726).
    let first = StandIn::new("taken-first", 2.0, None);
    let launch = first.launch_in_background(&Starting::default());
    let mut second = StandIn::new("taken-second", 0.0, Some(EXIT_TURN_TAKEN));
    second.order.socket = first.order.socket.clone();
    let told = Mutex::new(Vec::new());
    second
        .launcher
        .launch_and_follow(&second.order, &Starting::default(), &|what| {
            told.lock().unwrap().push(what);
        });
    let asked = first.read("asked");
    assert!(
        asked.iter().any(|line| line.contains(r#""op":"follow""#)),
        "the first shim was followed: {asked:?}"
    );
    assert_eq!(told.lock().unwrap().last(), Some(&Told::Gone));
    let Launched::Ready(mut child) = launch.join().unwrap() else {
        panic!("the first stand-in was to say it is ready");
    };
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_stop_while_a_taken_turn_waits_for_its_shim_to_listen_reaches_that_shim() {
    // The second launch finds the turn taken by a shim that listens two seconds after it
    // started, and the turn is stopped in between (726).
    let first = StandIn::new("taken-stop-first", 2.0, None);
    let first_launch = first.launch_in_background(&Starting::default());
    let mut second = StandIn::new("taken-stop-second", 0.0, Some(EXIT_TURN_TAKEN));
    second.order.socket = first.order.socket.clone();
    let starting = Starting::default();
    let (launcher, order, held) = (
        second.launcher.clone(),
        second.order.clone(),
        starting.clone(),
    );
    let began = std::time::Instant::now();
    let launch = std::thread::spawn(move || launcher.launch(&order, &held));
    // Both stand-ins note their start in the first one's place; the second leaves at once.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while first.read("started").len() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "the second never started"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        starting.stop(4_321),
        "still starting: the launch keeps the Stop"
    );
    assert!(matches!(launch.join().unwrap(), Launched::TurnTaken));
    assert!(
        began.elapsed() < Duration::from_secs(8),
        "the shim answered: the launch did not wait out its ten seconds"
    );
    let stops: Vec<String> = first
        .read("asked")
        .into_iter()
        .filter(|line| line.contains(r#""op":"stop""#))
        .collect();
    assert_eq!(stops.len(), 1, "told once: {stops:?}");
    let stop: serde_json::Value = serde_json::from_str(&stops[0]).unwrap();
    assert_eq!(stop["grace_ms"], 4_321, "{stop}");
    assert!(
        !starting.stop(1_000),
        "it listens: a later Stop is for the socket"
    );
    let Launched::Ready(mut child) = first_launch.join().unwrap() else {
        panic!("the first stand-in was to say it is ready");
    };
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_rejoined_shim_that_listens_late_is_followed_and_stopped_once_it_listens() {
    // A Host started again while a turn's shim was starting: the shim has made its spool
    // and listens two seconds later (728). A Stop and a follow without the wait find
    // nothing; with it, both reach the shim.
    let shim = StandIn::new("rejoin-late", 2.0, None);
    let launch = shim.launch_in_background(&Starting::default());
    let spool = shim.dir.join("7.jsonl");
    std::fs::write(&spool, "").unwrap();
    assert!(may_be_starting(std::slice::from_ref(&spool)));
    let socket = shim.order.socket.clone();
    stop_rejoined(&socket, 1, false);
    let (at, began) = (socket.clone(), std::time::Instant::now());
    let stopping = std::thread::spawn(move || stop_rejoined(&at, 4_321, true));
    let told = Mutex::new(Vec::new());
    follow_rejoined(&socket, true, &|what| told.lock().unwrap().push(what));
    stopping.join().unwrap();
    assert!(
        began.elapsed() < Duration::from_secs(8),
        "the shim answered: nothing waited out its ten seconds"
    );
    let asked = shim.read("asked");
    assert!(
        asked.iter().any(|line| line.contains(r#""op":"follow""#)),
        "followed: {asked:?}"
    );
    let stops: Vec<serde_json::Value> = asked
        .iter()
        .filter(|line| line.contains(r#""op":"stop""#))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        stops.len(),
        1,
        "the Stop sent in the gap without waiting is lost: {asked:?}"
    );
    assert_eq!(stops[0]["grace_ms"], 4_321);
    assert_eq!(told.lock().unwrap().last(), Some(&Told::Gone));
    let Launched::Ready(mut child) = launch.join().unwrap() else {
        panic!("the stand-in was to say it is ready");
    };
    assert!(child.wait().unwrap().success());
}

#[test]
fn a_rejoined_turn_whose_shim_is_long_gone_is_found_gone_at_once() {
    let dir = std::env::temp_dir().join(format!("clarp-launcher-gone-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let spool = dir.join("7.jsonl");
    std::fs::write(&spool, "").unwrap();
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(600);
    std::fs::File::options()
        .write(true)
        .open(&spool)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    assert!(!may_be_starting(std::slice::from_ref(&spool)));
    assert!(!may_be_starting(&[dir.join("8.jsonl")]), "no spool at all");
    let began = std::time::Instant::now();
    let told = Mutex::new(Vec::new());
    follow_rejoined(&dir.join("7.sock"), false, &|what| {
        told.lock().unwrap().push(what);
    });
    stop_rejoined(&dir.join("7.sock"), 1_000, false);
    assert!(began.elapsed() < Duration::from_secs(1));
    assert_eq!(*told.lock().unwrap(), vec![Told::SpoolChanged, Told::Gone]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_spools_of_a_turn_are_those_of_its_attempts_and_its_fork() {
    let dir =
        std::env::temp_dir().join(format!("clarp-launcher-spools-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for name in [
        "7.jsonl",
        "7.2.jsonl",
        "7.1001.jsonl",
        "70.jsonl",
        "7.stdin",
        "7.x.jsonl",
        "8.jsonl",
    ] {
        std::fs::write(dir.join(name), "").unwrap();
    }
    let mut found: Vec<String> = spools_of(&dir, TurnId(7))
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    found.sort();
    assert_eq!(found, ["7.1001.jsonl", "7.2.jsonl", "7.jsonl"]);
    assert!(spools_of(&dir.join("none"), TurnId(7)).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_stop_is_carried_out_by_the_launch_of_its_own_turn_only() {
    let mut launches = Launches::default();
    let socket = Path::new("/run/a1-7.sock");
    let starting = launches.begin(TurnId(7), socket);
    assert!(
        !launches.stop(TurnId(8), socket, 1_000),
        "another turn's Stop"
    );
    assert!(
        !launches.stop(TurnId(7), Path::new("/run/a1-7-2.sock"), 1_000),
        "another attempt's socket"
    );
    assert!(
        starting.may_start(),
        "neither touched this launch: it may still start"
    );
    assert!(launches.stop(TurnId(7), socket, 1_000));
    assert!(!starting.may_start());
    // A launch whose thread is gone is no longer looked at.
    let gone = launches.begin(TurnId(9), socket);
    drop(gone);
    assert!(!launches.stop(TurnId(9), socket, 1_000));
}
