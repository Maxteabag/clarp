use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

use super::*;

fn vectors() -> Value {
    serde_json::from_str(include_str!("../tests/fixtures/chirp-vectors.json")).unwrap()
}

fn sha256_hex(bytes: &[u8]) -> String {
    // The fixture names each piece by its SHA-256, and this crate has no hasher: the
    // few lines of it are here for the test alone.
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let mut padded = bytes.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&(bytes.len() as u64 * 8).to_be_bytes());
    for block in padded.chunks(64) {
        let mut words = [0u32; 64];
        for (at, four) in block.chunks(4).enumerate() {
            words[at] = u32::from_be_bytes([four[0], four[1], four[2], four[3]]);
        }
        for at in 16..64 {
            let s0 = words[at - 15].rotate_right(7)
                ^ words[at - 15].rotate_right(18)
                ^ (words[at - 15] >> 3);
            let s1 = words[at - 2].rotate_right(17)
                ^ words[at - 2].rotate_right(19)
                ^ (words[at - 2] >> 10);
            words[at] = words[at - 16]
                .wrapping_add(s0)
                .wrapping_add(words[at - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for at in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choice = (e & f) ^ (!e & g);
            let one = h
                .wrapping_add(s1)
                .wrapping_add(choice)
                .wrapping_add(K[at])
                .wrapping_add(words[at]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let two = s0.wrapping_add(majority);
            (h, g, f, e, d, c, b, a) =
                (g, f, e, d.wrapping_add(one), c, b, a, one.wrapping_add(two));
        }
        for (held, new) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *held = held.wrapping_add(new);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

#[test]
fn speech_child_drops_the_host_token() {
    if crate::run_with_fixture_host_token("chirp::tests::speech_child_drops_the_host_token") {
        return;
    }
    let script = "test -z \"${CLARP_HOST_TOKEN+x}\" || exit 9; exec cat";
    let args = vec!["/bin/sh".into(), "-c".into(), script.into()];
    assert_eq!(pcm(&args, b"sample").unwrap(), b"sample");
}

#[test]
fn a_language_is_named_and_a_clip_is_cut_as_the_python_host_does() {
    let vectors = vectors();
    assert_eq!(vectors["sample_rate"], SAMPLE_RATE);
    assert_eq!(vectors["piece_seconds"], PIECE_SECONDS);
    assert_eq!(vectors["token_url"], TOKEN_URL);
    let tags = vectors["tags"].as_array().unwrap();
    assert!(tags.len() >= 18);
    for case in tags {
        let language = case["language"].as_str().unwrap();
        assert_eq!(
            language_tag(language),
            case["tag"].as_str().unwrap(),
            "{case}"
        );
        let asked: Vec<&str> = case["asked"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tag| tag.as_str().unwrap())
            .collect();
        assert_eq!(languages_asked(language), asked, "{case}");
    }
    let cuts = vectors["pieces"].as_array().unwrap();
    assert!(cuts.len() >= 7);
    for case in cuts {
        let length = usize::try_from(case["bytes"].as_u64().unwrap()).unwrap();
        let seconds = usize::try_from(case["seconds"].as_u64().unwrap()).unwrap();
        let sound: Vec<u8> = (0..length).map(|at| (at % 251) as u8).collect();
        let made: Vec<(u64, String)> = pieces(&sound, seconds)
            .iter()
            .map(|piece| (piece.len() as u64, sha256_hex(piece)))
            .collect();
        let wanted: Vec<(u64, String)> = case["pieces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|piece| {
                (
                    piece["bytes"].as_u64().unwrap(),
                    piece["sha256"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        assert_eq!(
            made, wanted,
            "{} bytes in pieces of {seconds} s",
            case["bytes"]
        );
    }
}

#[test]
fn bytes_are_written_as_text_and_a_form_as_a_form() {
    assert_eq!(to_base64(b""), "");
    assert_eq!(to_base64(b"f"), "Zg==");
    assert_eq!(to_base64(b"fo"), "Zm8=");
    assert_eq!(to_base64(b"foo"), "Zm9v");
    assert_eq!(to_base64(b"foobar"), "Zm9vYmFy");
    assert_eq!(to_base64(&[0xff, 0xfe, 0xfd, 0xfc]), "//79/A==");
    assert_eq!(
        form_encoded(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", "1//a b+c/d=e&f")
        ]),
        "grant_type=refresh_token&refresh_token=1%2F%2Fa+b%2Bc%2Fd%3De%26f"
    );
}

/// What a stand-in for Google answers a request with, by its place among the requests.
type Script = Vec<(&'static str, String)>;

/// A stand-in for Google on this machine: tokens and speech at one address. It answers
/// the requests in the order of its script and keeps what it was asked.
fn stand_in(script: Script) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let taken: Arc<Mutex<Vec<String>>> = Arc::default();
    let keeps = taken.clone();
    std::thread::spawn(move || {
        let mut script = script.into_iter();
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let request = whole_request(&mut stream);
            keeps.lock().unwrap().push(request);
            let Some((status, body)) = script.next() else {
                break;
            };
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                     Connection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(reply.as_bytes());
        }
    });
    (address, taken)
}

fn whole_request(stream: &mut TcpStream) -> String {
    let (mut seen, mut buffer) = (Vec::new(), [0u8; 8192]);
    loop {
        let text = String::from_utf8_lossy(&seen).to_string();
        if let Some(at) = text.find("\r\n\r\n") {
            let length = text.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                let named = name.eq_ignore_ascii_case("content-length");
                named.then(|| value.trim().parse::<usize>().ok())?
            });
            if seen.len() >= at + 4 + length.unwrap_or(0) {
                return text;
            }
        }
        match stream.read(&mut buffer) {
            Ok(read) if read > 0 => seen.extend_from_slice(&buffer[..read]),
            _ => return String::from_utf8_lossy(&seen).to_string(),
        }
    }
}

/// The owner's account in a file of its own, and an engine that asks the stand-in.
fn engine(address: &str, name: &str) -> (Chirp, PathBuf) {
    let file =
        std::env::temp_dir().join(format!("clarp-chirp-{name}-{}.json", std::process::id()));
    let account = json!({
        "type": "authorized_user", "refresh_token": "renews/it self",
        "client_id": "client-1", "client_secret": "secret-1",
    });
    std::fs::write(&file, account.to_string()).unwrap();
    let (credentials, token_url) = (file.clone(), format!("{address}/token"));
    let asks: Asks = Box::new(move || {
        Some(Account {
            credentials: credentials.clone(),
            project: "project-1".to_string(),
            location: "eu".to_string(),
        })
    });
    // The "clip" is plain sound already: the decoder passes it through.
    let chirp = Chirp::new("chirp_3", asks)
        .at(token_url, address)
        .decoded_by(vec!["cat".to_string()]);
    (chirp, file)
}

fn hear(chirp: &Chirp, sound: &[u8], language: Option<&str>) -> Result<Heard, Deaf> {
    let clip = Clip {
        audio: sound,
        content_type: "audio/mp4",
    };
    let asked = Asked {
        listen_for: "Maximus",
        language,
        wait: Duration::from_secs(1),
    };
    chirp.hear(clip, asked)
}

fn token(value: &str) -> (&'static str, String) {
    (
        "200 OK",
        json!({ "access_token": value, "expires_in": 3600 }).to_string(),
    )
}

fn heard(text: &str) -> (&'static str, String) {
    let answer = json!({ "results": [{ "alternatives": [{ "transcript": text }] }] });
    ("200 OK", answer.to_string())
}

#[test]
fn only_google_audio_requests_count_as_sent() {
    let refusal = ("400 Bad Request", "{}".to_string());
    for (name, script, sent, count) in [
        ("token-only", vec![refusal.clone(); 2], false, 2),
        (
            "sent-piece",
            vec![token("fixture"), refusal, heard("Next.")],
            true,
            3,
        ),
    ] {
        let (address, taken) = stand_in(script);
        let (chirp, file) = engine(&address, name);
        let chirp = chirp.in_pieces_of(1);
        let audio = vec![0; 2 * BYTES_PER_SECOND];
        let clip = Clip {
            audio: &audio,
            content_type: "audio/wav",
        };
        let asked = Asked {
            listen_for: "",
            language: Some("en"),
            wait: Duration::ZERO,
        };
        let mut observed = Observation::default();
        assert!(chirp.hear_observed(clip, asked, &mut observed).is_err());
        assert_eq!(observed.handed.as_deref(), Some("en"));
        assert_eq!(observed.sent(), sent, "{name}");
        let requests = taken.lock().unwrap();
        assert_eq!(requests.len(), count, "{name}");
        if !sent {
            assert!(
                requests
                    .iter()
                    .all(|request| request.starts_with("POST /token "))
            );
        }
        std::fs::remove_file(file).unwrap();
    }
}

#[test]
fn a_clip_is_heard_as_the_owners_account_in_the_languages_of_its_agent() {
    let (address, taken) = stand_in(vec![
        token("token-1"),
        heard(" Åpne døra. "),
        heard("Open the door."),
    ]);
    let (chirp, file) = engine(&address, "heard");
    let said = hear(&chirp, &[1, 2, 3, 4], Some("no,en")).unwrap();
    assert_eq!(said.segments[0].text, "Åpne døra.");
    assert!((said.seconds - 4.0 / 32_000.0).abs() < 1e-9);
    // The token is kept while it lasts: the next clip buys none.
    let said = hear(&chirp, &[5, 6], None).unwrap();
    assert_eq!(said.segments[0].text, "Open the door.");
    let taken = taken.lock().unwrap().clone();
    assert_eq!(taken.len(), 3);
    // The token was bought with what the owner's file holds, as a form.
    assert!(taken[0].starts_with("POST /token "), "{}", taken[0]);
    assert!(taken[0].ends_with(
        "grant_type=refresh_token&refresh_token=renews%2Fit+self&client_id=client-1&client_secret=secret-1"
    ));
    // The clip was asked of the owner's project, where it is, as that account.
    let first = &taken[1];
    assert!(
        first.starts_with("POST /v2/projects/project-1/locations/eu/recognizers/_:recognize "),
        "{first}"
    );
    let lower = first.to_lowercase();
    assert!(lower.contains("authorization: bearer token-1"));
    assert!(lower.contains("x-goog-user-project: project-1"));
    let body: Value = serde_json::from_str(first.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(
        body["config"],
        json!({
            "autoDecodingConfig": {}, "model": "chirp_3", "languageCodes": ["nb-NO", "en-US"],
            "features": { "enableAutomaticPunctuation": true },
        })
    );
    // The sound went as a file of its kind: the few bytes that say so, then the sound.
    let file_sent = pieces(&[1, 2, 3, 4], PIECE_SECONDS).remove(0);
    assert_eq!(body["content"], to_base64(&file_sent));
    // Nobody named a language: English, as the Host's is.
    let body: Value = serde_json::from_str(taken[2].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body["config"]["languageCodes"], json!(["en-US"]));
    std::fs::remove_file(file).unwrap();
}

#[test]
fn a_token_that_is_refused_is_bought_anew_and_a_busy_provider_is_asked_once_more() {
    let (address, taken) = stand_in(vec![
        token("old"),
        ("401 Unauthorized", r#"{"error": "expired"}"#.to_string()),
        token("new"),
        heard("Second try."),
        ("503 Service Unavailable", "busy".to_string()),
        heard("Third."),
        ("503 Service Unavailable", "busy".to_string()),
        ("503 Service Unavailable", "still busy".to_string()),
        (
            "400 Bad Request",
            r#"{"error": "no such model"}"#.to_string(),
        ),
    ]);
    let (chirp, file) = engine(&address, "again");
    assert_eq!(
        hear(&chirp, &[1, 2], None).unwrap().segments[0].text,
        "Second try."
    );
    assert_eq!(
        hear(&chirp, &[1, 2], None).unwrap().segments[0].text,
        "Third."
    );
    // Busy twice: that is the answer. And what is refused for what was asked is not
    // asked again.
    assert_eq!(
        hear(&chirp, &[1, 2], None),
        Err(Deaf::Failed("Google STT HTTP 503: still busy".to_string()))
    );
    assert_eq!(
        hear(&chirp, &[1, 2], None),
        Err(Deaf::Failed(
            r#"Google STT HTTP 400: {"error": "no such model"}"#.to_string()
        ))
    );
    let taken = taken.lock().unwrap().clone();
    let asked: Vec<&str> = taken
        .iter()
        .map(|request| request.split(' ').nth(1).unwrap())
        .collect();
    let speech = "/v2/projects/project-1/locations/eu/recognizers/_:recognize";
    assert_eq!(
        asked,
        [
            "/token", speech, "/token", speech, speech, speech, speech, speech, speech
        ]
    );
    assert!(
        taken[3]
            .to_lowercase()
            .contains("authorization: bearer new")
    );
    std::fs::remove_file(file).unwrap();
}

#[test]
fn a_long_clip_is_heard_in_pieces_and_a_silent_one_is_nothing() {
    let (address, taken) =
        stand_in(vec![token("t"), heard("One."), heard(""), heard("Three.")]);
    let (chirp, file) = engine(&address, "pieces");
    let chirp = chirp.in_pieces_of(1);
    let sound = vec![7u8; 2 * BYTES_PER_SECOND + 10];
    // The pieces are asked for together, so which request the stand-in answers with
    // which text is not the order of the clip; all three texts are heard, without the
    // empty one.
    let said = hear(&chirp, &sound, Some("en")).unwrap();
    let mut words: Vec<&str> = said.segments[0].text.split(' ').collect();
    words.sort_unstable();
    assert_eq!(words, ["One.", "Three."]);
    assert_eq!(taken.lock().unwrap().len(), 4);
    // No sound at all: nothing is asked, and nothing was said.
    assert_eq!(hear(&chirp, &[], None), Ok(Heard::default()));
    assert_eq!(taken.lock().unwrap().len(), 4);
    std::fs::remove_file(file).unwrap();
}

#[test]
fn what_is_missing_is_said_in_the_python_hosts_words() {
    let nobody: Asks = Box::new(|| None);
    let chirp = Chirp::new("chirp_3", nobody);
    assert_eq!(
        hear(&chirp, &[1], None),
        Err(Deaf::Failed(
            "Google credentials are not configured".to_string()
        ))
    );
    let account = |credentials: &str, project: &str| -> Asks {
        let (credentials, project) = (PathBuf::from(credentials), project.to_string());
        Box::new(move || {
            Some(Account {
                credentials: credentials.clone(),
                project: project.clone(),
                location: "eu".to_string(),
            })
        })
    };
    let no_project = Chirp::new("chirp_3", account("/nowhere", ""));
    assert_eq!(
        hear(&no_project, &[1], None),
        Err(Deaf::Failed(
            "[google_stt] project is not configured".to_string()
        ))
    );
    let cat = || vec!["cat".to_string()];
    let no_file = Chirp::new("chirp_3", account("/nowhere/at/all.json", "p")).decoded_by(cat());
    let Err(Deaf::Failed(why)) = hear(&no_file, &[1], None) else {
        panic!("a file that is not there was read");
    };
    assert!(why.starts_with("cannot read Google credentials: "), "{why}");
    // A file of another kind of account.
    let other =
        std::env::temp_dir().join(format!("clarp-chirp-other-{}.json", std::process::id()));
    std::fs::write(&other, r#"{"type": "service_account"}"#).unwrap();
    let wrong = Chirp::new("chirp_3", account(other.to_str().unwrap(), "p")).decoded_by(cat());
    assert_eq!(
        hear(&wrong, &[1], None),
        Err(Deaf::Failed(
            "Google credentials must be an authorized_user ADC file \
                 (gcloud auth application-default login)"
                .to_string()
        ))
    );
    std::fs::remove_file(other).unwrap();
    // No decoder on this machine, and one that fails.
    let none = Chirp::new("chirp_3", account("/nowhere", "p"))
        .decoded_by(vec!["clarp-no-such-decoder".to_string()]);
    assert_eq!(
        hear(&none, &[1], None),
        Err(Deaf::Failed("ffmpeg is not installed".to_string()))
    );
    let fails = Chirp::new("chirp_3", account("/nowhere", "p")).decoded_by(vec![
        "sh".to_string(),
        "-c".to_string(),
        "cat > /dev/null; printf '%s\\n' 'no audio in it' >&2; exit 3".to_string(),
    ]);
    assert_eq!(
        hear(&fails, &[1], None),
        Err(Deaf::Failed(
            "could not decode audio: no audio in it".to_string()
        ))
    );
}

#[test]
fn pcm_fast_path_extracts_16k_mono_s16le_wav_without_ffmpeg() {
    let samples: Vec<u8> = vec![1, 2, 3, 4, 5, 6, 7, 8];
    let wav = pieces(&samples, PIECE_SECONDS).remove(0);
    assert_eq!(try_extract_pcm_16k_mono_s16le(&wav), Some(samples.clone()));

    // Extra odd-length metadata chunk before `data` is skipped with RIFF word alignment.
    let mut with_junk = Vec::new();
    with_junk.extend_from_slice(&wav[..36]);
    with_junk.extend_from_slice(b"JUNK");
    with_junk.extend_from_slice(&3_u32.to_le_bytes());
    with_junk.extend_from_slice(b"abc\0");
    with_junk.extend_from_slice(&wav[36..]);
    assert_eq!(try_extract_pcm_16k_mono_s16le(&with_junk), Some(samples));

    // Non-16kHz, stereo, non-WAV, and truncated inputs decline the fast path.
    let mut stereo = wav.clone();
    stereo[22..24].copy_from_slice(&2_u16.to_le_bytes());
    assert_eq!(try_extract_pcm_16k_mono_s16le(&stereo), None);
    let mut rate_44k = wav.clone();
    rate_44k[24..28].copy_from_slice(&44_100_u32.to_le_bytes());
    assert_eq!(try_extract_pcm_16k_mono_s16le(&rate_44k), None);
    assert_eq!(try_extract_pcm_16k_mono_s16le(b"not a wav"), None);
    assert_eq!(try_extract_pcm_16k_mono_s16le(&wav[..wav.len() - 1]), None);
}
