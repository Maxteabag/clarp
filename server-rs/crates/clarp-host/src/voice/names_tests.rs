use super::*;
use serde_json::json;
use std::io::{BufRead, BufReader};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::thread;

struct Catalogue {
    addr: std::net::SocketAddr,
    failures: Arc<AtomicU8>,
    asked: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Catalogue {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut server = Self {
            addr: listener.local_addr().unwrap(),
            failures: Arc::default(),
            asked: Arc::default(),
            stop: Arc::default(),
            worker: None,
        };
        let (asked, failures, stop) = (
            server.asked.clone(),
            server.failures.clone(),
            server.stop.clone(),
        );
        server.worker = Some(thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                stream
                    .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_owned();
                loop {
                    line.clear();
                    let read = reader.read_line(&mut line).unwrap();
                    if read == 0 || line == "\r\n" {
                        break;
                    }
                }
                asked.lock().unwrap().push(path.clone());
                let failures = failures.load(Ordering::SeqCst);
                let elevenlabs = path.starts_with("/v1/voices/");
                let catalogue = path.starts_with("/voices?");
                let error = match failures {
                    1 => Some(503),
                    2 if !elevenlabs => Some(503),
                    4 if catalogue => Some(401),
                    5 if catalogue => Some(403),
                    6 if !catalogue && !elevenlabs => Some(403),
                    7 if elevenlabs => Some(401),
                    8 if elevenlabs => Some(403),
                    _ => None,
                };
                let (status, body) = if let Some(error) = error {
                    (error, json!({}))
                } else if path.contains("starting_after=next%2Fpage") {
                    (
                        200,
                        json!({"data":[{"id":"c2","name":"Second","language":"no","visibility":"all"}]}),
                    )
                } else if path.starts_with("/voices?") {
                    (
                        200,
                        json!({"data":[{"id":"c1","name":"Updated","language":"en","access":"public","is_owner":false}],
                        "has_more":failures != 3,"next_page":"next/page"}),
                    )
                } else if path == "/voices/c%2Bmissing" && failures != 3 {
                    (200, json!({"name":"Looked Up"}))
                } else if elevenlabs {
                    let name = if failures == 2 {
                        "New Eleven - description"
                    } else {
                        "Eleven Name - description"
                    };
                    (200, json!({"name": name}))
                } else {
                    (404, json!({}))
                };
                let body = body.to_string();
                write!(stream, "HTTP/1.1 {status} Synthetic\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }));
        server
    }
}

impl Drop for Catalogue {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct Temp(PathBuf);

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn voice_names_refresh_uses_its_private_file_and_bounded_provider_calls() {
    let server = Catalogue::start();
    let root = Temp(crate::once::a_place("voice-names-test").unwrap());
    let path = root.0.join("voice-names.json");
    let desk = Desk::new(path.clone());
    assert!(desk.start_due(&Sources::default()));

    let initial = br#"{ "cartesia": {"c1":"Old name","retired":"Preserve old voice"}, "elevenlabs": {"old":"Keep this too"} }"#;
    fs::write(&path, initial).unwrap();
    desk.read().unwrap();
    assert!(desk.start_due(&Sources::default()));
    let stale =
        SystemTime::now() - voice_names::REFRESH_EVERY - std::time::Duration::from_secs(5);
    File::open(&path).unwrap().set_modified(stale).unwrap();
    desk.read().unwrap();
    assert!(desk.start_due(&Sources::default()));
    assert_eq!(desk.snapshot().1, Some(digest(initial)));
    let mut used = Used::new();
    for id in ["c1", "c+missing"] {
        record(&mut used, CARTESIA, id.into(), "Fixture");
    }
    for id in 0..109 {
        record(&mut used, ELEVENLABS, format!("e{id:03}"), "");
    }
    record(
        &mut used,
        ELEVENLABS,
        "01234567-0123-0123-0123-012345678901".into(),
        "",
    );
    record(
        &mut used,
        ELEVENLABS,
        r#"{"cartesia":"fixture"}"#.into(),
        "",
    );
    let no_keys_path = root.0.join("no-keys.json");
    let no_keys = Desk::new(no_keys_path.clone());
    no_keys.refresh(&Sources::default(), &used, false).unwrap();
    assert_eq!(fs::read(&no_keys_path).unwrap(), br#"{"_format":2}"#);
    assert!(!no_keys.start_due(&Sources::default()));
    fs::write(
        &no_keys_path,
        br#"{"cartesia":{"c1":"Old name"},"_catalogue":{"cartesia":{"c1":{}}}}"#,
    )
    .unwrap();
    no_keys.refresh(&Sources::default(), &used, false).unwrap();
    let (upgraded, _) = no_keys.snapshot();
    assert_eq!(upgraded.names[CARTESIA]["c1"], "Old name");
    assert!(upgraded.catalogue.is_empty());
    assert_eq!(upgraded.format, Some(2));
    assert!(!no_keys.start_due(&Sources::default()));
    File::open(&no_keys_path)
        .unwrap()
        .set_modified(stale)
        .unwrap();
    let no_keys_modified = fs::metadata(&no_keys_path).unwrap().modified().unwrap();
    no_keys.refresh(&Sources::default(), &used, false).unwrap();
    assert_eq!(
        fs::metadata(&no_keys_path).unwrap().modified().unwrap(),
        no_keys_modified
    );
    assert!(server.asked.lock().unwrap().is_empty());

    let endpoint = format!("http://{}", server.addr);
    let sources = Sources {
        cartesia: Some(Provider {
            key: "fixture".into(),
            endpoint: format!("{endpoint}/voices"),
        }),
        elevenlabs: Some(Provider {
            key: "fixture".into(),
            endpoint,
        }),
    };
    {
        let _running = desk.refreshing.lock().unwrap();
        desk.refresh(&sources, &used, false).unwrap();
        assert!(server.asked.lock().unwrap().is_empty());
    }
    desk.refresh(&sources, &used, false).unwrap();
    let sent = server.asked.lock().unwrap().clone();
    assert_eq!(sent.len(), 103);
    assert!(sent[0].starts_with("/voices?") && !sent[0].contains("language="));
    assert!(sent[1].contains("starting_after=next%2Fpage"));
    assert_eq!(sent[2], "/voices/c%2Bmissing");
    assert_eq!(sent[3], "/v1/voices/e000");
    assert_eq!(sent[102], "/v1/voices/e099");
    let (names, signature) = desk.snapshot();
    assert_eq!(names.names[CARTESIA]["retired"], "Preserve old voice");
    assert_eq!(names.names[CARTESIA]["c1"], "Updated");
    assert_eq!(names.names[CARTESIA]["c2"], "Second");
    assert_eq!(names.names[CARTESIA]["c+missing"], "Looked Up");
    assert_eq!(
        names.catalogue[CARTESIA]["c1"],
        CatalogueVoice {
            language: "en".into(),
            public: true,
            owner: false
        }
    );
    assert_eq!(names.names[ELEVENLABS]["old"], "Keep this too");
    assert_eq!(names.names[ELEVENLABS]["e000"], "Eleven Name");
    assert_ne!(signature, Some(digest(initial)));
    assert!(!desk.start_due(&Sources::default()));

    use std::os::unix::fs::MetadataExt as _;
    let after = fs::read(&path).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&after).unwrap()["_format"],
        2
    );
    assert!(names.catalogue[CARTESIA]["c2"].public);
    assert!(names.catalogue[CARTESIA]["c2"].owner);
    let reopened = Desk::new(path.clone());
    reopened.read().unwrap();
    assert!(!reopened.start_due(&Sources::default()));
    assert_eq!(signature, Some(digest(&after)));
    let inode = fs::metadata(&path).unwrap().ino();
    File::open(&path).unwrap().set_modified(stale).unwrap();
    desk.refresh(&sources, &used, false).unwrap();
    assert_eq!(desk.snapshot(), (names.clone(), signature.clone()));
    assert_eq!(fs::read(&path).unwrap(), after);
    assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    assert!(!desk.start_due(&Sources::default()));

    File::open(&path).unwrap().set_modified(stale).unwrap();
    let previous_modified = fs::metadata(&path).unwrap().modified().unwrap();
    server.failures.store(1, Ordering::SeqCst);
    assert!(desk.refresh(&sources, &used, false).unwrap());
    assert_eq!(
        fs::metadata(&path).unwrap().modified().unwrap(),
        previous_modified
    );
    assert!(desk.start_due(&sources));
    assert_eq!(desk.snapshot(), (names.clone(), signature.clone()));
    assert_eq!(fs::read(&path).unwrap(), after);
    assert_eq!(server.asked.lock().unwrap().len(), 307);

    server.failures.store(2, Ordering::SeqCst);
    assert!(desk.refresh(&sources, &used, false).unwrap());
    let (after_partial, changed) = desk.snapshot();
    assert_eq!(after_partial.names[CARTESIA], names.names[CARTESIA]);
    assert_eq!(after_partial.names[ELEVENLABS]["e000"], "New Eleven");
    assert_eq!(after_partial.names[ELEVENLABS]["old"], "Keep this too");
    assert_ne!(changed, signature);
    assert_eq!(
        fs::metadata(&path).unwrap().modified().unwrap(),
        previous_modified
    );
    assert!(desk.start_due(&sources));
    assert_eq!(server.asked.lock().unwrap().len(), 408);

    server.failures.store(3, Ordering::SeqCst);
    desk.refresh(&sources, &used, false).unwrap();
    let (deleted, digest) = desk.snapshot();
    assert_eq!(deleted.gone[CARTESIA], BTreeSet::from(["c+missing".into()]));
    assert!(!deleted.names[CARTESIA].contains_key("c+missing"));
    assert_eq!(deleted.names[CARTESIA]["c2"], "Second");
    assert!(!deleted.catalogue[CARTESIA].contains_key("c2"));
    assert!(!desk.start_due(&sources));
    desk.refresh(&sources, &used, false).unwrap();
    assert_eq!(desk.snapshot(), (deleted, digest));
}

#[test]
fn voice_names_remember_refused_keys_and_retry_only_the_catalogue() {
    let server = Catalogue::start();
    let root = Temp(crate::once::a_place("voice-names-refusal").unwrap());
    let endpoint = format!("http://{}", server.addr);
    let mut sources = Sources {
        cartesia: Some(Provider {
            key: "fixture-old".into(),
            endpoint: format!("{endpoint}/voices"),
        }),
        elevenlabs: None,
    };
    let mut used = Used::new();
    record(&mut used, CARTESIA, "c+missing".into(), "");
    for id in ["e001", "e002"] {
        record(&mut used, ELEVENLABS, id.into(), "");
    }
    let asked = || std::mem::take(&mut *server.asked.lock().unwrap());
    for (mode, status, attempts) in [(4, 401, 3), (5, 403, 1)] {
        let path = root.0.join(format!("refusal-{status}.json"));
        let desk = Desk::new(path.clone());
        server.failures.store(mode, Ordering::SeqCst);
        assert!(!desk.refresh(&sources, &used, false).unwrap());
        assert_eq!(asked().len(), attempts);
        let file = fs::read_to_string(&path).unwrap();
        assert!(!file.contains("fixture-old"));
        let saved: Value = serde_json::from_str(&file).unwrap();
        assert_eq!(saved["_refused"][CARTESIA]["status"], status);
        assert_eq!(
            saved["_refused"][CARTESIA]["key"],
            voice_names::key_mark("fixture-old")
        );

        let reopened = Desk::new(path);
        reopened.read().unwrap();
        assert!(!reopened.start_due(&sources));
        assert!(!reopened.refresh(&sources, &used, false).unwrap());
        assert!(asked().is_empty());

        sources.cartesia.as_mut().unwrap().key = "fixture-new".into();
        assert!(reopened.start_due(&sources));
        server.failures.store(6, Ordering::SeqCst);
        assert!(!reopened.refresh(&sources, &used, false).unwrap());
        let calls = asked();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2], "/voices/c%2Bmissing");
        assert!(reopened.snapshot().0.refused.is_empty());
        assert!(!reopened.start_due(&sources));
        sources.cartesia.as_mut().unwrap().key = "fixture-old".into();
    }

    sources.elevenlabs = Some(Provider {
        key: "fixture-eleven".into(),
        endpoint,
    });
    let desk = Desk::new(root.0.join("retry.json"));
    server.failures.store(2, Ordering::SeqCst);
    assert!(desk.refresh(&sources, &used, false).unwrap());
    let calls = asked();
    assert_eq!(calls.len(), 3);
    assert_eq!(&calls[1..], ["/v1/voices/e001", "/v1/voices/e002"]);
    server.failures.store(0, Ordering::SeqCst);
    assert!(!desk.refresh(&sources, &used, true).unwrap());
    let calls = asked();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|path| path.starts_with("/voices?")));

    sources.cartesia = None;
    server.failures.store(7, Ordering::SeqCst);
    assert!(!desk.refresh(&sources, &used, false).unwrap());
    assert_eq!(asked(), ["/v1/voices/e001"]);
    assert_eq!(desk.snapshot().0.refused[ELEVENLABS].status, 401);
    assert!(!desk.refresh(&sources, &used, false).unwrap());
    assert!(asked().is_empty());

    sources.elevenlabs.as_mut().unwrap().key = "fixture-eleven-new".into();
    assert!(desk.start_due(&sources));
    server.failures.store(8, Ordering::SeqCst);
    assert!(!desk.refresh(&sources, &used, false).unwrap());
    assert_eq!(asked(), ["/v1/voices/e001", "/v1/voices/e002"]);
    assert!(desk.snapshot().0.refused.is_empty());
}
