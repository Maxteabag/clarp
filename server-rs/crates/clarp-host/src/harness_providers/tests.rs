use super::*;

#[test]
fn the_store_is_replaced_whole_0600_in_a_new_0700_folder() {
    use std::os::unix::fs::PermissionsExt as _;
    let root =
        std::env::temp_dir().join(format!("clarp-provider-store-{}", crate::ids::hex(6)));
    let path = root.join("data").join("opencode").join("auth.json");
    write_store(&path, "{}\n").unwrap();
    write_store(&path, "{\n  \"x\": 1\n}\n").unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "{\n  \"x\": 1\n}\n"
    );
    assert_eq!((mode(&path), mode(path.parent().unwrap())), (0o600, 0o700));
    let left: Vec<_> = std::fs::read_dir(path.parent().unwrap()).unwrap().collect();
    assert_eq!(left.len(), 1, "nothing is left beside the store");
    let _ = std::fs::remove_dir_all(&root);
}

/// The interleaving the train's gate once met by chance, written out: an asker whose
/// listing read what was remembered before a probe's result was kept, and whose question
/// reaches the desk after that probe was given back, is decided by what is kept by then.
#[test]
fn a_probe_runs_one_at_a_time_and_never_once_a_fresh_result_is_kept() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (asks, _inbox) = mpsc::channel();
    let mut actor = Actor {
        asks,
        tasks: Map::new(),
        sessions: HashMap::new(),
        attempts: 0,
        probing: false,
        home: PathBuf::new(),
        timeout: Duration::ZERO,
    };
    let kept = Arc::new(AtomicBool::new(false));
    let asker = || {
        let kept = kept.clone();
        Box::new(move || kept.load(Ordering::SeqCst))
    };
    let decide = |actor: &mut Actor, fresh: Box<dyn FnOnce() -> bool + Send>| {
        let (reply, mut answered) = oneshot::channel();
        actor.handle(Ask::Probe { fresh, reply });
        answered.try_recv().unwrap()
    };
    assert!(
        decide(&mut actor, asker()),
        "nothing is kept: the first asker probes"
    );
    assert!(!decide(&mut actor, asker()), "one probe at a time");
    // Asked while that probe ran, decided after its result was kept and it was given back.
    let late = asker();
    kept.store(true, Ordering::SeqCst);
    actor.handle(Ask::Probed);
    assert!(!decide(&mut actor, late), "what is kept by then decides");
    assert!(!decide(&mut actor, asker()), "and every asker after");
    assert!(!actor.probing, "a probe refused holds nothing");
    // Old again, or nothing kept by a probe that failed: the next asker probes.
    kept.store(false, Ordering::SeqCst);
    assert!(decide(&mut actor, asker()));
    actor.handle(Ask::Probed);
    assert!(decide(&mut actor, asker()));
}

#[test]
fn a_store_that_is_not_there_is_empty_and_one_that_cannot_be_read_is_refused() {
    let root = std::env::temp_dir().join(format!("clarp-provider-read-{}", crate::ids::hex(6)));
    assert_eq!(read_store(&root.join("auth.json")), Ok(None));
    std::fs::create_dir_all(root.join("auth.json")).unwrap();
    assert_eq!(read_store(&root.join("auth.json")), Err(()));
    let _ = std::fs::remove_dir_all(&root);
}
