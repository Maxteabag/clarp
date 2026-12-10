//! Google's Chirp: an engine that listens, reached over the network.
//!
//! Chirp takes whole clips: the phone decides where a turn of speech ends, and the Host sends
//! each finished clip to be recognised. It is the engine that gets short Norwegian clips
//! right, is told a set of languages a speaker moves between, and returns nothing for a
//! clip in which nobody speaks. The request is the Python Host's (`server/lib/google_stt.py`),
//! and so are the words it fails with.
//!
//! Google's speech interface takes no key. The engine speaks as the owner's own account:
//! the file `gcloud auth application-default login` wrote, which holds a token that renews
//! itself. That file is read where it is each time a token is needed, and nothing of it is
//! kept but the short-lived token it buys, in memory, until shortly before it runs out.
//!
//! One request takes at most a minute of sound. A clip is decoded once to plain sound (16
//! kHz, one channel) and a longer one is sent as pieces of 55 seconds, a few at a time, their
//! texts joined in order.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use crate::listen::{Asked, Clip, Deaf, Heard, Listener, Observation, shared_http_agent, strip};

/// Where a token that renews itself buys a short-lived one.
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// The sound a clip is decoded to: so many samples a second, 16 bits each, one channel.
pub const SAMPLE_RATE: u32 = 16_000;
const BYTES_PER_SECOND: usize = SAMPLE_RATE as usize * 2;

/// How much of a clip goes into one request.
pub const PIECE_SECONDS: usize = 55;

/// How many pieces of one clip are asked for at once.
const AT_ONCE: usize = 4;

/// The languages as Chirp names them. A code that is not listed is passed on as it is, and
/// so is one that is such a name already (`en-GB`).
const NAMED: [(&str, &str); 20] = [
    ("no", "nb-NO"),
    ("nb", "nb-NO"),
    ("nn", "nn-NO"),
    ("en", "en-US"),
    ("sv", "sv-SE"),
    ("da", "da-DK"),
    ("de", "de-DE"),
    ("fi", "fi-FI"),
    ("fr", "fr-FR"),
    ("es", "es-ES"),
    ("it", "it-IT"),
    ("nl", "nl-NL"),
    ("pl", "pl-PL"),
    ("pt", "pt-BR"),
    ("is", "is-IS"),
    ("ja", "ja-JP"),
    ("ko", "ko-KR"),
    ("zh", "cmn-Hans-CN"),
    ("uk", "uk-UA"),
    ("ru", "ru-RU"),
];

/// A language as Chirp is asked for it.
pub fn language_tag(code: &str) -> String {
    let code = strip(code);
    if code.contains('-') {
        return code.to_string();
    }
    let small = code.to_lowercase();
    match NAMED.iter().find(|(known, _)| *known == small) {
        Some((_, tag)) => (*tag).to_string(),
        None if small.is_empty() => "en-US".to_string(),
        None => small,
    }
}

/// The languages a clip is asked to be heard in: one, or the set a speaker moves between,
/// each once.
pub fn languages_asked(language: &str) -> Vec<String> {
    let mut asked: Vec<String> = Vec::new();
    for code in language_tag(language).split(',') {
        let tag = language_tag(code);
        if !asked.contains(&tag) {
            asked.push(tag);
        }
    }
    asked
}

/// Plain sound cut into files of at most `seconds` each, in order: each with the few bytes
/// in front that say what it is (a WAV file).
pub fn pieces(sound: &[u8], seconds: usize) -> Vec<Vec<u8>> {
    let step = (seconds * BYTES_PER_SECOND).max(1);
    sound
        .chunks(step)
        .map(|piece| {
            let length = u32::try_from(piece.len()).unwrap_or(u32::MAX);
            let mut file = Vec::with_capacity(piece.len() + 44);
            file.extend_from_slice(b"RIFF");
            file.extend_from_slice(&length.saturating_add(36).to_le_bytes());
            file.extend_from_slice(b"WAVEfmt ");
            file.extend_from_slice(&16_u32.to_le_bytes());
            // Plain samples, one channel.
            file.extend_from_slice(&1_u16.to_le_bytes());
            file.extend_from_slice(&1_u16.to_le_bytes());
            file.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
            file.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
            file.extend_from_slice(&2_u16.to_le_bytes());
            file.extend_from_slice(&16_u16.to_le_bytes());
            file.extend_from_slice(b"data");
            file.extend_from_slice(&length.to_le_bytes());
            file.extend_from_slice(piece);
            file
        })
        .collect()
}

/// Bytes as text in base 64.
fn to_base64(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// Names and values as a form is sent: what is no letter, digit or one of `_.-~` by its
/// number, a space as a plus.
pub(crate) fn form_encoded(fields: &[(&str, &str)]) -> String {
    let encoded = |text: &str| -> String {
        let mut out = String::with_capacity(text.len());
        for byte in text.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b'-' | b'~' => {
                    out.push(char::from(byte));
                }
                b' ' => out.push('+'),
                other => {
                    let _ = write!(out, "%{other:02X}");
                }
            }
        }
        out
    };
    let pairs = fields.iter();
    pairs
        .map(|(name, value)| format!("{}={}", encoded(name), encoded(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The account the engine speaks as, and where: read where the owner keeps them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    /// The file of the owner's own account (`application_default_credentials.json`).
    pub credentials: PathBuf,
    /// The project that is asked, and that pays.
    pub project: String,
    /// Where it is asked (`eu`).
    pub location: String,
}

/// Where the account is read when a clip is to be heard. `None`: this Host has none.
pub type Asks = Box<dyn Fn() -> Option<Account> + Send + Sync>;

pub struct Chirp {
    account: Asks,
    /// The model, by Google's own name (`chirp_3`).
    model: String,
    token_url: String,
    /// A stand-in's address in place of Google's own.
    speech_at: Option<String>,
    /// The program that turns a clip into plain sound, and what it is given.
    decoder: Vec<String>,
    /// How much of a clip goes into one request, in seconds.
    piece_seconds: usize,
    timeout: Duration,
    /// The short-lived tokens that were bought, by the file that bought them, each with
    /// when it runs out.
    tokens: Mutex<HashMap<PathBuf, (String, Instant)>>,
    /// Held while a token is bought: the pieces of one clip are asked for together, and
    /// only the first of them buys.
    buying: Mutex<()>,
}

/// What an answer that is no success is said to be: the status and the beginning of what
/// came with it.
fn refused(what: &str, status: u16, said: &str) -> String {
    let detail: String = said.chars().take(300).collect();
    let detail = match detail.as_str() {
        "" => "no reason given",
        detail => detail,
    };
    format!("{what} HTTP {status}: {detail}")
}

pub(crate) fn pcm_decoder() -> Vec<String> {
    [
        "ffmpeg",
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-threads",
        "1",
        "-i",
        "pipe:0",
        "-ac",
        "1",
        "-ar",
        "16000",
        "-f",
        "s16le",
        "pipe:1",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// Zero-spawn fast path for clips already encoded as 16 kHz mono 16-bit PCM WAV.
fn try_extract_pcm_16k_mono_s16le(audio: &[u8]) -> Option<Vec<u8>> {
    if audio.len() < 44 || &audio[..4] != b"RIFF" || &audio[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    let mut fmt_ok = false;
    let mut data_slice: Option<&[u8]> = None;
    while pos + 8 <= audio.len() {
        let id = &audio[pos..pos + 4];
        let size = u32::from_le_bytes([
            audio[pos + 4],
            audio[pos + 5],
            audio[pos + 6],
            audio[pos + 7],
        ]) as usize;
        let body_start = pos + 8;
        let body_end = body_start.checked_add(size)?;
        if body_end > audio.len() {
            return None;
        }
        if id == b"fmt " {
            if size < 16 {
                return None;
            }
            let format = u16::from_le_bytes([audio[body_start], audio[body_start + 1]]);
            let channels = u16::from_le_bytes([audio[body_start + 2], audio[body_start + 3]]);
            let rate = u32::from_le_bytes([
                audio[body_start + 4],
                audio[body_start + 5],
                audio[body_start + 6],
                audio[body_start + 7],
            ]);
            let bits = u16::from_le_bytes([audio[body_start + 14], audio[body_start + 15]]);
            if format != 1 || channels != 1 || rate != SAMPLE_RATE || bits != 16 {
                return None;
            }
            fmt_ok = true;
        } else if id == b"data" {
            data_slice = Some(&audio[body_start..body_end]);
            if fmt_ok {
                break;
            }
        }
        pos = body_end.checked_add(size & 1)?;
    }
    if fmt_ok {
        data_slice.map(<[u8]>::to_vec)
    } else {
        None
    }
}

/// A clip as plain sound, whatever it was recorded as.
pub(crate) fn pcm(decoder: &[String], audio: &[u8]) -> Result<Vec<u8>, String> {
    if decoder.first().map(String::as_str) == Some("ffmpeg")
        && let Some(raw) = try_extract_pcm_16k_mono_s16le(audio)
    {
        return Ok(raw);
    }
    let Some((program, given)) = decoder.split_first() else {
        return Err("ffmpeg is not installed".to_string());
    };
    let started = clarp_child::command(program)
        .args(given)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match started {
        Ok(child) => child,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err("ffmpeg is not installed".to_string());
        }
        Err(error) => return Err(format!("could not decode audio: {error}")),
    };
    let (mut to, mut from, mut complaints) =
        match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
            (Some(to), Some(from), Some(complaints)) => (to, from, complaints),
            _ => return Err("could not decode audio: the decoder has no pipes".to_string()),
        };
    let (done, is_done) = mpsc::channel();
    let outcome = std::thread::scope(|scope| {
        // The clip goes in while the sound comes out: neither waits for the other.
        scope.spawn(move || {
            let _ = to.write_all(audio);
        });
        scope.spawn(move || {
            let mut sound = Vec::with_capacity(audio.len().saturating_mul(8).min(4 * 1024 * 1024));
            let read = from.read_to_end(&mut sound).map(|_| sound);
            let mut said = String::new();
            let _ = complaints.read_to_string(&mut said);
            let _ = done.send((read, said));
        });
        let outcome = is_done.recv_timeout(Duration::from_secs(30));
        if outcome.is_err() {
            // It takes too long: it is ended, which ends both pipes.
            let _ = child.kill();
        }
        outcome
    });
    let ended = child.wait();
    match (outcome, ended) {
        (Ok((Ok(sound), _)), Ok(status)) if status.success() => Ok(sound),
        (Ok((_, said)), Ok(_)) => {
            let said: String = strip(&said).chars().take(200).collect();
            Err(format!("could not decode audio: {said}"))
        }
        (Err(_), _) => Err("could not decode audio: timed out".to_string()),
        (_, Err(error)) => Err(format!("could not decode audio: {error}")),
    }
}

impl Chirp {
    pub fn new(model: impl Into<String>, account: Asks) -> Self {
        Self {
            account,
            model: model.into(),
            token_url: TOKEN_URL.to_string(),
            speech_at: None,
            decoder: pcm_decoder(),
            piece_seconds: PIECE_SECONDS,
            timeout: Duration::from_secs(60),
            tokens: Mutex::default(),
            buying: Mutex::default(),
        }
    }

    /// The same engine at other addresses: stand-ins that answer as Google does, one for
    /// tokens and one for speech.
    pub fn at(mut self, token_url: impl Into<String>, speech: impl Into<String>) -> Self {
        self.token_url = token_url.into();
        self.speech_at = Some(speech.into());
        self
    }

    /// The same engine with another program for its decoder.
    pub fn decoded_by(mut self, decoder: Vec<String>) -> Self {
        self.decoder = decoder;
        self
    }

    /// The same engine with other pieces.
    pub fn in_pieces_of(mut self, seconds: usize) -> Self {
        self.piece_seconds = seconds;
        self
    }

    /// One request, answered with JSON. `Err` is why not, in the Python Host's words.
    fn post(
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
        timeout: Duration,
        what: &str,
        audio: Option<&Observation>,
    ) -> Result<Value, String> {
        let mut request = shared_http_agent()
            .post(url)
            .config()
            .timeout_global(Some(timeout))
            .build();
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        // How it failed, and nothing of what was sent.
        let failed = |error: &dyn std::fmt::Display| format!("{what} request failed: {error}");
        let send = || request.send(body);
        let response = match audio {
            Some(observed) => observed.send_http(send),
            None => send(),
        };
        let mut response = response.map_err(|error| failed(&error))?;
        let status = response.status().as_u16();
        let said = response
            .body_mut()
            .read_to_string()
            .map_err(|error| failed(&error))?;
        if !(200..300).contains(&status) {
            return Err(refused(what, status, &said));
        }
        serde_json::from_str(&said).map_err(|error| failed(&error))
    }

    fn tokens(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, (String, Instant)>> {
        self.tokens.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A short-lived token for the owner's account: the one that was bought before while
    /// it lasts another minute, or a new one.
    fn token(&self, credentials: &Path) -> Result<String, String> {
        // One buys at a time: whoever waited finds the token the first one bought.
        let _one_at_a_time = self.buying.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((token, runs_out)) = self.tokens().get(credentials)
            && *runs_out > Instant::now() + Duration::from_secs(60)
        {
            return Ok(token.clone());
        }
        let (token, lasts) = Self::refresh_token(credentials, &self.token_url)?;
        let runs_out = Instant::now() + Duration::from_secs_f64(lasts.unwrap_or(3_600.0));
        self.tokens()
            .insert(credentials.to_path_buf(), (token.clone(), runs_out));
        Ok(token)
    }

    /// Exchange an authorized-user ADC refresh token for a short-lived access token.
    pub(crate) fn refresh_token(
        credentials: &Path,
        token_url: &str,
    ) -> Result<(String, Option<f64>), String> {
        let read = std::fs::read_to_string(credentials)
            .map_err(|error| error.to_string())
            .and_then(|text| {
                serde_json::from_str::<Value>(&text).map_err(|error| error.to_string())
            });
        let account = read.map_err(|error| format!("cannot read Google credentials: {error}"))?;
        if account["type"] != "authorized_user" {
            return Err("Google credentials must be an authorized_user ADC file \
                        (gcloud auth application-default login)"
                .to_string());
        }
        let of = |name: &str| account[name].as_str().unwrap_or("").to_string();
        let (renews, client, secret) = (of("refresh_token"), of("client_id"), of("client_secret"));
        let form = form_encoded(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &renews),
            ("client_id", &client),
            ("client_secret", &secret),
        ]);
        let kind = [("Content-Type", "application/x-www-form-urlencoded")];
        let bought = Self::post(
            token_url,
            &kind,
            form.as_bytes(),
            Duration::from_secs(15),
            "Google token",
            None,
        )?;
        let Some(token) = bought["access_token"]
            .as_str()
            .filter(|token| !token.is_empty())
        else {
            return Err("Google token response had no access_token".to_string());
        };
        let lasts = bought["expires_in"].as_f64().filter(|lasts| *lasts > 0.0);
        Ok((token.to_string(), lasts))
    }
}

type GoogleTokenMap = HashMap<(PathBuf, String), (String, Instant)>;

fn google_tokens() -> &'static Mutex<GoogleTokenMap> {
    static TOKENS: OnceLock<Mutex<GoogleTokenMap>> = OnceLock::new();
    TOKENS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn google_token_buying() -> &'static Mutex<()> {
    static BUYING: OnceLock<Mutex<()>> = OnceLock::new();
    BUYING.get_or_init(|| Mutex::new(()))
}

/// Process-wide cached OAuth access token for Google TTS, keyed by `(credentials, token_url)`.
/// Returns `(token, from_cache)` so callers retry on HTTP 401 only when a cached token was used.
pub(crate) fn cached_google_token(
    credentials: &Path,
    token_url: &str,
) -> Result<(String, bool), String> {
    let key = (credentials.to_path_buf(), token_url.to_owned());
    if let Some((token, runs_out)) = google_tokens()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        && *runs_out > Instant::now() + Duration::from_secs(60)
    {
        return Ok((token.clone(), true));
    }
    let _buying = google_token_buying()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some((token, runs_out)) = google_tokens()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&key)
        && *runs_out > Instant::now() + Duration::from_secs(60)
    {
        return Ok((token.clone(), true));
    }
    let (token, lasts) = Chirp::refresh_token(credentials, token_url)?;
    let runs_out = Instant::now() + Duration::from_secs_f64(lasts.unwrap_or(3_600.0));
    google_tokens()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(key, (token.clone(), runs_out));
    Ok((token, false))
}

/// Evicts a cached Google OAuth access token after an HTTP 401 refusal.
pub(crate) fn invalidate_google_token(credentials: &Path, token_url: &str) {
    google_tokens()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(credentials.to_path_buf(), token_url.to_owned()));
}

impl Chirp {
    /// The text of one piece. A token that is refused is bought anew once, and a request
    /// that is stuck or meets a busy provider is made once more.
    fn recognised(
        &self,
        piece: &[u8],
        account: &Account,
        languages: &[String],
        observed: &Observation,
    ) -> Result<String, String> {
        let host = match account.location.as_str() {
            "global" => "speech.googleapis.com".to_string(),
            location => format!("{location}-speech.googleapis.com"),
        };
        let base = match &self.speech_at {
            Some(stand_in) => stand_in.trim_end_matches('/').to_string(),
            None => format!("https://{host}"),
        };
        let url = format!(
            "{base}/v2/projects/{}/locations/{}/recognizers/_:recognize",
            account.project, account.location
        );
        let body = json!({
            "config": {
                "autoDecodingConfig": {},
                "model": self.model,
                "languageCodes": languages,
                "features": { "enableAutomaticPunctuation": true },
            },
            "content": to_base64(piece),
        })
        .to_string();
        // Chirp answers a piece in a second or two, so a long wait is a request that is
        // stuck: it is given up early and made once more.
        let seconds = piece.len() as f64 / BYTES_PER_SECOND as f64;
        let patience =
            Duration::from_secs_f64((8.0 + seconds / 5.0).min(self.timeout.as_secs_f64()));
        let mut answer = Err(String::new());
        for attempt in 0..2 {
            let token = self.token(&account.credentials)?;
            let bearer = format!("Bearer {token}");
            let headers = [
                ("Authorization", bearer.as_str()),
                ("x-goog-user-project", account.project.as_str()),
                ("Content-Type", "application/json"),
            ];
            answer = Self::post(
                &url,
                &headers,
                body.as_bytes(),
                patience,
                "Google STT",
                Some(observed),
            );
            let Err(why) = &answer else { break };
            let refused_token = why.contains("HTTP 401");
            if refused_token {
                self.tokens().remove(&account.credentials);
            }
            let stuck =
                why.contains("timed out") || why.contains("HTTP 5") || why.contains("HTTP 429");
            if attempt == 1 || !(refused_token || stuck) {
                break;
            }
        }
        let answer = answer?;
        let mut texts = Vec::new();
        for result in answer["results"].as_array().into_iter().flatten() {
            if let Some(text) = result["alternatives"][0]["transcript"].as_str() {
                let text = strip(text);
                if !text.is_empty() {
                    texts.push(text.to_string());
                }
            }
        }
        Ok(texts.join(" "))
    }
}

impl Listener for Chirp {
    fn hear_observed(
        &self,
        clip: Clip<'_>,
        asked: Asked<'_>,
        observed: &mut Observation,
    ) -> Result<Heard, Deaf> {
        observed.note_handed(asked.language);
        let Some(account) = (self.account)() else {
            let none = "Google credentials are not configured";
            return Err(Deaf::Failed(none.to_string()));
        };
        if account.project.is_empty() {
            let none = "[google_stt] project is not configured";
            return Err(Deaf::Failed(none.to_string()));
        }
        let sound = pcm(&self.decoder, clip.audio).map_err(Deaf::Failed)?;
        let seconds = sound.len() as f64 / BYTES_PER_SECOND as f64;
        if sound.is_empty() {
            return Ok(Heard::default());
        }
        let languages = languages_asked(asked.language.unwrap_or("en"));
        let files = pieces(&sound, self.piece_seconds);
        if files.len() == 1 {
            let text = self
                .recognised(&files[0], &account, &languages, observed)
                .map_err(Deaf::Failed)?;
            return Ok(Heard::text(text, seconds));
        }
        let mut texts: Vec<String> = Vec::with_capacity(files.len());
        let observed: &Observation = observed;
        // A few pieces at a time, and their texts in the order of the clip.
        for together in files.chunks(AT_ONCE) {
            let heard: Vec<Result<String, String>> = std::thread::scope(|scope| {
                let asked: Vec<_> = together
                    .iter()
                    .map(|piece| {
                        scope.spawn(|| self.recognised(piece, &account, &languages, observed))
                    })
                    .collect();
                let cut_off = || Err("Google STT request failed: its thread ended".to_string());
                asked
                    .into_iter()
                    .map(|piece| piece.join().unwrap_or_else(|_| cut_off()))
                    .collect()
            });
            for text in heard {
                texts.push(text.map_err(Deaf::Failed)?);
            }
        }
        texts.retain(|text| !text.is_empty());
        Ok(Heard::text(texts.join(" "), seconds))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "chirp_tests.rs"]
mod tests;
