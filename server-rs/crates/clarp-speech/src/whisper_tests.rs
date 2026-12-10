use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::AtomicU32;

use super::*;

static PLACES: AtomicU32 = AtomicU32::new(0);

#[test]
fn speech_child_drops_the_host_token() {
    if crate::run_with_fixture_host_token("whisper::tests::speech_child_drops_the_host_token") {
        return;
    }
    let script = "test -z \"${CLARP_HOST_TOKEN+x}\" || exit 9";
    let mut worker = Worker::new("/bin/sh", "synthetic");
    worker.args = vec![
        "-c".into(),
        format!("{script}; read -r line; echo '{{\"event\":\"ready\"}}'; read -r line"),
    ];
    worker.load_within = Duration::from_secs(3);
    assert!(load(&worker).is_ok());
}

#[test]
fn a_model_is_given_half_the_cores_four_at_most_and_one_at_least() {
    let given: Vec<u32> = [0, 1, 2, 3, 4, 6, 8, 9, 64]
        .into_iter()
        .map(threads_for)
        .collect();
    assert_eq!(given, [1, 1, 1, 1, 2, 3, 4, 4, 4]);
}

/// A worker that hears nothing and answers as the real one does: how many bytes the clip
/// has, and a piece it is not sure was speech. What it is prompted with says how it
/// misbehaves. (A line with a backslash in it is written with `printf`: what `echo`
/// makes of one differs from shell to shell.)
const STAND_IN: &str = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"op":"load"'*)
      case "$line" in
        *'"model_source":"broken"'*|*'/broken"'*)
          printf '%s\n' '{"event":"load_error","error":"no such model\n  File \"worker.py\", line 1"}'
          exit 1 ;;
      esac
      echo 'a line that is no JSON'
      echo '{"event":"ready"}' ;;
    *'"op":"transcribe"'*)
      id=${line#*\"id\":\"}; id=${id%%\"*}
      path=${line#*\"path\":\"}; path=${path%%\"*}
      case "$line" in
        *'"prompt":"fail"'*) echo "{\"id\":\"$id\",\"error\":\"synthetic failure\"}" ;;
        *'"prompt":"die"'*) exit 3 ;;
        *)
          case "$line" in *'"prompt":"slow"'*) sleep 1 ;; esac
          bytes=$(wc -c < "$path" | tr -d ' ')
          language=none
          case "$line" in *'"language":"nb"'*) language=nb ;; esac
          echo "{\"id\":\"stale\",\"segments\":[]}"
          echo "{\"id\":\"$id\",\"segments\":[{\"text\":\" heard $bytes bytes in $language.\",\"no_speech_prob\":0.1},{\"text\":\" noise\",\"no_speech_prob\":0.9}]}" ;;
      esac ;;
    *'"op":"quit"'*) exit 0 ;;
  esac
done
"#;

struct Place {
    dir: PathBuf,
}

impl Place {
    fn new() -> Self {
        let number = PLACES.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "clarp-whisper-test-{}-{number}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("clips")).unwrap();
        let script = dir.join("worker.sh");
        std::fs::write(&script, STAND_IN).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn worker(&self, model: &str) -> Worker {
        Worker {
            args: vec![self.dir.join("worker.sh").to_string_lossy().to_string()],
            scratch: self.dir.join("clips"),
            load_within: Duration::from_secs(30),
            hear_within: Duration::from_secs(30),
            ..Worker::new("sh", model)
        }
    }

    fn clips(&self) -> usize {
        std::fs::read_dir(self.dir.join("clips")).unwrap().count()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn clip() -> Clip<'static> {
    Clip {
        audio: b"made-up audio",
        content_type: "audio/mp4",
    }
}

fn asked(listen_for: &str, wait_ms: u64) -> Asked<'_> {
    Asked {
        listen_for,
        language: None,
        wait: Duration::from_millis(wait_ms),
    }
}

fn until(what: &str, mut holds: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !holds() {
        assert!(Instant::now() < end, "waited in vain for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn an_installed_variant_loads_before_its_first_clip() {
    let place = Place::new();
    let default = Whisper::new(place.worker("small.en"));
    let variant = default
        .installed_variant("faster-whisper:medium", &place.dir, None)
        .unwrap();
    assert!(variant.ready());
    assert!(!default.ready());
    let mut observed = crate::listen::Observation::default();
    let heard = variant
        .hear_observed(clip(), asked("", 0), &mut observed)
        .unwrap();
    assert_eq!(observed.handed.as_deref(), Some("auto"));
    assert!(heard.segments[0].text.contains("13 bytes"));
    let broken =
        default.installed_variant("faster-whisper:broken", &place.dir.join("broken"), None);
    assert!(matches!(broken, Err(Deaf::Failed(why)) if why.contains("no such model")));
}

#[test]
fn a_worker_loads_its_model_and_then_hears_clips() {
    let place = Place::new();
    let whisper = Whisper::new(place.worker("small.en"));
    assert!(!whisper.ready());
    // The first clip starts the worker, and is told that it is loading.
    assert_eq!(whisper.hear(clip(), asked("", 0)), Err(Deaf::Loading));
    until("the model to be loaded", || whisper.ready());
    let heard = whisper.hear(clip(), asked("Clarp, Maximus", 0)).unwrap();
    assert_eq!(
        heard.segments,
        [
            Segment {
                text: " heard 13 bytes in none.".to_string(),
                no_speech_prob: 0.1
            },
            Segment {
                text: " noise".to_string(),
                no_speech_prob: 0.9
            },
        ]
    );
    assert!(heard.seconds >= 0.0);
    assert_eq!(place.clips(), 0, "a clip that was heard is not kept");
    // A clip can say which language is spoken in it.
    let other = Asked {
        language: Some("nb"),
        ..asked("", 0)
    };
    let heard = whisper.hear(clip(), other).unwrap();
    assert_eq!(heard.segments[0].text, " heard 13 bytes in nb.");
    assert!(whisper.ready());
}

#[test]
fn a_worker_started_ahead_is_ready_when_the_first_clip_comes() {
    let place = Place::new();
    let whisper = Whisper::new(place.worker("small.en"));
    whisper.warm();
    until("the model to be loaded", || whisper.ready());
    assert!(whisper.hear(clip(), asked("", 0)).is_ok());
}

#[test]
fn one_clip_is_heard_at_a_time_and_the_next_waits_or_is_told_busy() {
    let place = Place::new();
    let whisper = Arc::new(Whisper::new(place.worker("small.en")));
    whisper.warm();
    until("the model to be loaded", || whisper.ready());
    let slow = {
        let whisper = Arc::clone(&whisper);
        std::thread::spawn(move || whisper.hear(clip(), asked("slow", 0)))
    };
    until("the slow clip to be taken", || {
        matches!(locked(&whisper.shared).state, State::Hearing)
    });
    // Who does not wait is told it is busy; who waits long enough is heard after.
    assert_eq!(whisper.hear(clip(), asked("", 0)), Err(Deaf::Busy));
    assert!(whisper.hear(clip(), asked("", 20_000)).is_ok());
    assert!(slow.join().unwrap().is_ok());
    assert_eq!(place.clips(), 0);
}

#[test]
fn a_worker_that_says_why_stays_and_one_that_dies_is_started_again() {
    let place = Place::new();
    let whisper = Whisper::new(place.worker("small.en"));
    whisper.warm();
    until("the model to be loaded", || whisper.ready());
    assert_eq!(
        whisper.hear(clip(), asked("fail", 0)),
        Err(Deaf::Failed("synthetic failure".to_string()))
    );
    assert!(whisper.ready(), "it said why: it is as good as before");
    assert!(whisper.hear(clip(), asked("", 0)).is_ok());
    // It falls over in the middle of a clip.
    assert_eq!(
        whisper.hear(clip(), asked("die", 0)),
        Err(Deaf::Failed(ENDED.to_string()))
    );
    assert!(!whisper.ready());
    assert_eq!(place.clips(), 0, "the clip it died over is removed too");
    // The next clip starts another worker.
    assert_eq!(whisper.hear(clip(), asked("", 0)), Err(Deaf::Loading));
    until("the model to be loaded again", || whisper.ready());
    assert!(whisper.hear(clip(), asked("", 0)).is_ok());
}

#[test]
fn a_model_that_does_not_load_is_said_so_and_a_worker_that_is_not_there_too() {
    let place = Place::new();
    let whisper = Whisper::new(place.worker("broken"));
    whisper.warm();
    until("the load to fail", || {
        matches!(locked(&whisper.shared).state, State::Broken { .. })
    });
    assert_eq!(
        whisper.hear(clip(), asked("", 0)),
        Err(Deaf::Failed(
            "the transcription model did not load: no such model".to_string()
        ))
    );
    assert!(!whisper.ready());

    let nowhere = Worker::new(place.dir.join("no-such-program"), "small.en");
    let whisper = Whisper::new(nowhere);
    whisper.warm();
    until("the start to fail", || {
        matches!(locked(&whisper.shared).state, State::Broken { .. })
    });
    let Err(Deaf::Failed(why)) = whisper.hear(clip(), asked("", 0)) else {
        panic!("a worker that is not there hears nothing");
    };
    assert!(
        why.starts_with("the transcription worker could not be started"),
        "{why}"
    );
}

fn fake_python_worker(place: &Place, idle_after: Option<Duration>) -> Worker {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tools/whisper-worker.py");
    Worker {
        args: vec![script.to_string()],
        env: vec![("CLARP_WHISPER_FAKE".into(), "1".into())],
        scratch: place.dir.join("clips"),
        load_within: Duration::from_secs(30),
        hear_within: Duration::from_secs(30),
        idle_after,
        ..Worker::new("python3", "small.en")
    }
}

#[test]
fn worker_defaults_to_ten_minute_idle_timeout() {
    let worker = Worker::new("python3", "small.en");
    assert_eq!(worker.idle_after, Some(Duration::from_secs(600)));
}

#[test]
fn lazy_start_idle_unload_and_transparent_respawn_with_fake_worker() {
    let place = Place::new();
    let whisper = Whisper::new(fake_python_worker(&place, Some(Duration::from_millis(80))));

    // Starts completely down with no worker process spawned.
    assert!(!whisper.ready());
    assert!(matches!(locked(&whisper.shared).state, State::Down));

    // First transcription lazily spawns the worker, waits for readiness, and succeeds.
    let first = whisper.hear(clip(), asked("", 10_000)).unwrap();
    assert_eq!(first.segments[0].text, " fake transcript.");
    assert!(whisper.ready());
    let first_pid = match &locked(&whisper.shared).state {
        State::Up(running) => running.child.id(),
        _ => panic!("expected worker to be Up right after transcription"),
    };

    // Once idle_after elapses with no clips, the reaper cleanly unloads to State::Down.
    until("idle worker to unload", || {
        let guard = locked(&whisper.shared);
        matches!(guard.state, State::Down) && !guard.reaper_running
    });
    assert!(!whisper.ready());
    #[cfg(target_os = "linux")]
    until("idle-reaped worker process to exit", || {
        !Path::new(&format!("/proc/{first_pid}")).exists()
    });

    // Next transcription transparently respawns a fresh worker and succeeds.
    let second = whisper.hear(clip(), asked("", 10_000)).unwrap();
    assert_eq!(second.segments[0].text, " fake transcript.");
    assert!(whisper.ready());
    let second_pid = match &locked(&whisper.shared).state {
        State::Up(running) => running.child.id(),
        _ => panic!("expected respawned worker to be Up"),
    };
    assert_ne!(first_pid, second_pid);

    // Unloads cleanly a second time after going idle again.
    until("respawned worker to unload after idle", || {
        let guard = locked(&whisper.shared);
        matches!(guard.state, State::Down) && !guard.reaper_running
    });
    assert!(!whisper.ready());
}

#[test]
fn activity_resets_idle_deadline_and_none_pins_worker() {
    let place = Place::new();
    // Activity before idle_after keeps the same worker alive without respawning.
    let active = Whisper::new(fake_python_worker(&place, Some(Duration::from_millis(350))));
    assert!(active.hear(clip(), asked("", 10_000)).is_ok());
    let pid = match &locked(&active.shared).state {
        State::Up(running) => running.child.id(),
        _ => panic!("expected worker Up"),
    };
    for _ in 0..3 {
        std::thread::sleep(Duration::from_millis(150));
        assert!(active.hear(clip(), asked("", 10_000)).is_ok());
        let current_pid = match &locked(&active.shared).state {
            State::Up(running) => running.child.id(),
            _ => panic!("expected worker Up during active use"),
        };
        assert_eq!(current_pid, pid, "activity must reset the idle deadline");
    }
    until("active worker to unload once silent", || {
        matches!(locked(&active.shared).state, State::Down)
    });

    // `idle_after: None` pins the worker with no idle reaper spawned.
    let pinned = Whisper::new(fake_python_worker(&place, None));
    assert!(pinned.hear(clip(), asked("", 10_000)).is_ok());
    std::thread::sleep(Duration::from_millis(120));
    {
        let guard = locked(&pinned.shared);
        assert!(matches!(guard.state, State::Up(_)));
        assert!(!guard.reaper_running);
    }
    assert!(pinned.ready());
}
