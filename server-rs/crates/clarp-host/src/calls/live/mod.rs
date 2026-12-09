//! Rings held as live voice calls, at the Host's edge.
//!
//! The rules are the kernel's: what a call is told ([`clarp_kernel::live_call`]), the ring
//! and its grant ([`clarp_kernel::rings`]), and the session between a phone and the voice
//! ([`clarp_kernel::live_session`]). Here is what a Host adds: the profiles as their folders
//! have them, the requests of an app (`POST /calls/live`, the close and the switch of a
//! call, a phone's own switch for rings), and the socket of a call (`GET /calls/ring/live`),
//! on which one task owns one session and stands between the phone and the voice.
//!
//! Where the authority of a call lies is on its ring, and the rings are the desk's
//! ([`super::Desk`]), under its one lock. Every step of a session takes that lock, writes on
//! the ring, and only then tells either side; and a request that ends a call tells its
//! session so before it lets go of the lock. So a call is never retired and its session not
//! told, and nothing is sent for a call that has lost its authority.
//!
//! The voice is a provider's, reached with the owner's key over a socket of its own
//! (`wss://api.openai.com/v1/live/sessions`); in a test it is a stand-in on this machine. The
//! routes answer as the Python Host's do (`server/lib/routes/calls.py`,
//! `agent_ring_live.py`, `agent_ring_live_socket.py`, `docs/agent-rings.md`).

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::body::Bytes;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use clarp_kernel::calls::Refused;
use clarp_kernel::live_call::{self, Found, Scan};
use clarp_kernel::live_session::{self as rules, Book, Wire};
use clarp_kernel::python;
use clarp_kernel::rings::{self, Android, Claim, Minted, Profiles, Rings};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};

use super::{answered, caller, ring_asked, text};
use crate::edge::{App, Principal};
use crate::fleet::Directory;
use crate::ids;

mod desk;
mod session;
#[cfg(test)]
mod tests;

pub(crate) use session::{Voice, dial, dial_at};
use session::socket;
/// Where the voice of a live call is reached.
const VOICE_URL: &str = "wss://api.openai.com/v1/live/sessions";
/// How long the voice has to take the connection.
const VOICE_OPENS_WITHIN: Duration = Duration::from_secs(20);
/// How long the voice is given to take the word that the call is over.
const VOICE_ENDS_WITHIN: Duration = Duration::from_secs(1);
/// How long a switch to an ordinary call waits for the session of the live one to end.
const SESSION_ENDS_WITHIN: Duration = Duration::from_secs(5);
/// How many names of a folder of profiles are read at most, to find its first ones.
const NAMES_READ: usize = 4096;

// ---- the profiles ----------------------------------------------------------------------

/// The profiles of this Host, as their folders have them: `<data>/agent-live/profiles`,
/// each a folder of its name with a `profile.json` and the files that pins.
pub struct Shelf {
    root: PathBuf,
    /// The agents known to take the user's calls live, as it was kept before this request.
    known: Option<String>,
    /// And as it is to be kept after it, where that changed.
    keep: RefCell<Option<String>>,
}

impl Shelf {
    pub(super) fn of(app: &App, known: Option<String>) -> Self {
        let root = app.config.data_dir.join("agent-live").join("profiles");
        Self::at(root, known)
    }

    /// The profiles of one folder.
    fn at(root: PathBuf, known: Option<String>) -> Self {
        Self {
            root,
            known,
            keep: RefCell::new(None),
        }
    }

    /// What is to be kept of the agents that take the user's calls, where it changed.
    pub(super) fn to_keep(&self) -> Option<String> {
        self.keep.borrow().clone()
    }

    /// The folder of a profile, where the name is one a profile can have.
    fn folder(&self, profile_id: &str) -> Option<PathBuf> {
        live_call::profile_name(profile_id).then(|| self.root.join(profile_id))
    }

    /// The folder of profiles as it is found: its first entries in the order of their names,
    /// one more than are looked at.
    fn found(&self) -> Result<Vec<Found>, std::io::Error> {
        let mut names: Vec<(String, bool)> = Vec::new();
        for entry in std::fs::read_dir(&self.root)?.take(NAMES_READ) {
            let entry = entry?;
            // Whether it is a folder itself: a link to one is none.
            let is_folder = entry.file_type().is_ok_and(|kind| kind.is_dir());
            names.push((entry.file_name().to_string_lossy().into_owned(), is_folder));
        }
        names.sort();
        names.truncate(live_call::PROFILES_SCANNED + 1);
        let found = names.into_iter().map(|(name, is_folder)| {
            let held = std::fs::File::open(self.root.join(&name).join("profile.json"));
            // One byte more than a profile may be, so that one too large is seen to be.
            let profile = held.ok().and_then(|file| {
                use std::io::Read;
                let mut bytes = Vec::new();
                let most = live_call::PROFILE_BYTES as u64 + 1;
                file.take(most).read_to_end(&mut bytes).ok().map(|_| bytes)
            });
            Found {
                name,
                is_folder,
                profile,
            }
        });
        Ok(found.collect())
    }

    /// Which agents take the user's calls live, by what the profiles say now.
    fn taking(&self, strict: bool) -> live_call::Taking {
        let known = self.keep.borrow().clone().or_else(|| self.known.clone());
        let found = self.found();
        let scan = match &found {
            Ok(found) => Scan::Folders(found),
            Err(none) if none.kind() == std::io::ErrorKind::NotFound => Scan::NotThere,
            Err(_) => Scan::Unreadable,
        };
        let taking = live_call::taking(known.as_deref(), scan, strict);
        if let Some(keep) = &taking.keep {
            *self.keep.borrow_mut() = Some(keep.clone());
        }
        taking
    }
}

impl Profiles for Shelf {
    fn profile(&self, profile_id: &str) -> Option<String> {
        std::fs::read_to_string(self.folder(profile_id)?.join("profile.json")).ok()
    }

    fn file(&self, profile_id: &str, name: &str) -> Option<Vec<u8>> {
        let folder = self.folder(profile_id)?.canonicalize().ok()?;
        let file = folder.join(name).canonicalize().ok()?;
        // No link leads out of a profile.
        if !file.starts_with(&folder) {
            return None;
        }
        std::fs::read(file).ok()
    }

    fn takes_calls(&self, session: &str) -> Result<Option<String>, Refused> {
        let taking = self.taking(true);
        taking.takes?;
        Ok(taking.available.get(session).cloned())
    }
}

/// The Android phones' push rows that say how they can hold a ring's conversation.
pub(super) fn androids(directory: &Directory) -> Vec<Android> {
    let rows = directory.push.active().filter(|row| row.provider == "fcm");
    rows.filter_map(|row| {
        let modes: Vec<String> = serde_json::from_str(&row.supported_conversation_modes).ok()?;
        (!modes.is_empty()).then(|| Android {
            owner: row.principal.clone(),
            modes,
        })
    })
    .collect()
}

// ---- the sessions that run -------------------------------------------------------------

/// A session that runs: how it is told that its call was ended beside it, and how it is
/// known that it is over.
pub struct Running {
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    stops: mpsc::UnboundedSender<String>,
    over: watch::Receiver<bool>,
}

impl Running {
    /// The call was retired on its ring: its session is to stop, for this reason.
    pub(super) fn stop(&self, reason: &str) {
        self.active
            .store(false, std::sync::atomic::Ordering::Release);
        let _ = self.stops.send(reason.to_string());
    }
}

/// The ring of a session's call, written on as the session says: under the desk's lock.
struct OnRing<'a> {
    rings: &'a mut Rings,
    call: (&'a str, i64),
    out: rings::Effects,
}

impl Book for OnRing<'_> {
    fn holds(&self) -> bool {
        self.rings.holds(self.call.0, self.call.1)
    }

    fn opening(&mut self) -> bool {
        self.rings.opening(self.call, &mut self.out)
    }

    fn under_way(&mut self) -> bool {
        self.rings.under_way(self.call, &mut self.out)
    }

    fn heard(&mut self) -> bool {
        self.rings.heard(self.call, &mut self.out)
    }

    fn retire(&mut self, reason: &str) -> bool {
        self.rings.retired(self.call, reason, &mut self.out)
    }
}

/// What a step of a session tells the two sides, in its order: told once the step is done
/// and the books are let go of.
#[derive(Default)]
struct ToTell {
    said: Vec<Said>,
    /// The voice's socket is known to be gone: nothing more is told it.
    voice_gone: bool,
}

enum Said {
    Phone(Value),
    PhoneRaw(String),
    Voice(Value),
    VoiceRaw(String),
    VoiceOver,
    PhoneOver,
}

impl Wire for ToTell {
    fn phone(&mut self, said: Value) {
        self.said.push(Said::Phone(said));
    }

    fn voice(&mut self, said: Value) -> bool {
        if self.voice_gone {
            return false;
        }
        self.said.push(Said::Voice(said));
        true
    }

    fn voice_over(&mut self) {
        self.said.push(Said::VoiceOver);
    }

    fn phone_over(&mut self) {
        self.said.push(Said::PhoneOver);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DirStamp {
    dev: u64,
    ino: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

fn dir_stamp_cacheable(path: &Path) -> Option<Option<DirStamp>> {
    use std::os::unix::fs::MetadataExt as _;
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {
            let modified = meta.modified().ok()?;
            if SystemTime::now().duration_since(modified).ok()? < Duration::from_secs(1) {
                return None;
            }
            Some(Some(DirStamp {
                dev: meta.dev(),
                ino: meta.ino(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime_sec: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
            }))
        }
        Ok(_) => None,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

fn profile_file_stamp(path: &Path) -> Option<Option<crate::owner::FileStamp>> {
    if let Some(stamp) = crate::owner::FileStamp::cacheable(path) {
        return Some(Some(stamp));
    }
    match std::fs::metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(None),
        _ => None,
    }
}

pub(super) struct CachedTaking {
    root: PathBuf,
    known: Option<String>,
    root_stamp: Option<DirStamp>,
    files: Vec<(PathBuf, Option<crate::owner::FileStamp>)>,
    takes: HashSet<String>,
    available: HashSet<String>,
}

struct ReadOnlyHoldBook;

impl Book for ReadOnlyHoldBook {
    fn holds(&self) -> bool {
        true
    }
    fn opening(&mut self) -> bool {
        false
    }
    fn under_way(&mut self) -> bool {
        false
    }
    fn heard(&mut self) -> bool {
        false
    }
    fn retire(&mut self, _reason: &str) -> bool {
        false
    }
}

/// Zero-allocation validation matching `python::b64decode` + non-empty even PCM sample length.
fn valid_b64_pcm(audio: &str) -> bool {
    let bytes = audio.as_bytes();
    let len = bytes.len();
    if len == 0 || len > rules::SOUND_SIGNS || !len.is_multiple_of(4) {
        return false;
    }
    let padded = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if padded > 2 {
        return false;
    }
    let body = &bytes[..len - padded];
    if !body
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return false;
    }
    let decoded = (len / 4) * 3 - padded;
    decoded > 0 && decoded.is_multiple_of(2)
}

/// Decodes standard base64 matching `python::b64decode` into a reusable scratch buffer.
fn decode_b64_into(text: &str, out: &mut Vec<u8>) -> bool {
    out.clear();
    let signs = text.as_bytes();
    if !signs.len().is_multiple_of(4) {
        return false;
    }
    let padded = signs.iter().rev().take_while(|&&b| b == b'=').count();
    if padded > 2 {
        return false;
    }
    let value = |sign: u8| -> Option<u32> {
        Some(u32::from(match sign {
            b'A'..=b'Z' => sign - b'A',
            b'a'..=b'z' => sign - b'a' + 26,
            b'0'..=b'9' => sign - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        }))
    };
    let last = signs.len() / 4;
    out.reserve(last * 3);
    for (place, four) in signs.chunks(4).enumerate() {
        let mut bits = 0u32;
        let filled = if place + 1 == last { 4 - padded } else { 4 };
        for (at, sign) in four.iter().enumerate() {
            let Some(digit) = (if at < filled { value(*sign) } else { Some(0) }) else {
                out.clear();
                return false;
            };
            bits = (bits << 6) | digit;
        }
        let whole = [(bits >> 16) as u8, (bits >> 8) as u8, bits as u8];
        out.extend_from_slice(&whole[..filled - 1]);
    }
    true
}

fn is_plain_json_ascii(text: &str) -> bool {
    text.bytes()
        .all(|b| (0x20..0x7f).contains(&b) && b != b'"' && b != b'\\')
}

/// Formats `session.output_audio.delta` matching `python::compact_ascii` with `preserve_order`.
fn encode_voice_audio_delta(piece: &str) -> String {
    if is_plain_json_ascii(piece) {
        let mut out = String::with_capacity(piece.len() + 47);
        out.push_str(r#"{"type":"session.output_audio.delta","delta":""#);
        out.push_str(piece);
        out.push_str(r#""}"#);
        out
    } else {
        python::compact_ascii(&json!({
            "type": "session.output_audio.delta",
            "delta": piece,
        }))
    }
}

/// Formats `session.input_audio.append` matching `python::dumps_ascii` with `preserve_order`.
fn encode_phone_audio_append(audio: &str) -> String {
    let mut out = String::with_capacity(audio.len() + 49);
    out.push_str(r#"{"type": "session.input_audio.append", "audio": ""#);
    out.push_str(audio);
    out.push_str(r#""}"#);
    out
}

#[derive(Deserialize)]
struct VoiceAudioDelta<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(default, borrow)]
    delta: Option<&'a str>,
}

#[derive(Deserialize)]
struct PhoneAudioAppend<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(default, borrow)]
    audio: Option<&'a str>,
}

fn valid_phone_audio(event: &Value) -> bool {
    event["audio"].as_str().is_some_and(valid_b64_pcm)
}


// ---- what an app asks ------------------------------------------------------------------

/// A refusal in the kernel's own form, for what a route itself refuses.
/// What a live call or ring is refused with for an agent whose words stay off the cloud.
pub(crate) const CLOUD_SPEECH_OFF: &str = "cloud_speech_off";

fn refusal(status: u16, error: &str) -> Refused {
    Refused {
        status,
        body: json!({ "ok": false, "error": error }),
    }
}

/// New names for an answered call: its id and its attempt, the owner's nonce and the ticket.
pub(super) struct Names([String; 4]);

impl Names {
    pub(super) fn new() -> Self {
        Self([ids::hex(16), ids::hex(16), ids::hex(32), ids::hex(32)])
    }

    pub(super) fn minted(&self) -> Minted<'_> {
        let [call, attempt, nonce, ticket] = &self.0;
        Minted {
            call,
            attempt,
            nonce,
            ticket,
        }
    }
}

/// A ring that was placed, and whom it is pushed to: the phones that are pushed it as an
/// incoming call (the token each left for calls and its side of the push service), and how
/// many Android phones a live ring would be told to.
pub(super) struct Placed {
    pub ring: rings::Ring,
    pub calls: Vec<(String, String)>,
    /// The ring is for a phone that left a token for calls, pushed or not.
    pub calls_asked: bool,
    pub android: usize,
}

/// Whom a ring that was just placed is pushed to, read under the desk's lock.
pub(super) fn placed(rings: &Rings, ring: rings::Ring, world: &rings::World) -> Placed {
    let phones = rings.rung_as_calls(&ring, world).into_iter();
    let calls = phones.map(|(_, token, environment)| (token, environment));
    let sent = rings.sent(&ring, "ring", world);
    Placed {
        calls: calls.collect(),
        calls_asked: sent.voip.is_some_and(|phones| !phones.is_empty()),
        android: sent.android.len(),
        ring,
    }
}

/// `POST /calls/live` with exactly `{agent, request_id, client_nonce}`: the user calls an
/// agent that takes calls live. The answer is the grant of a call already answered.
async fn user_call(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    headers: axum::http::HeaderMap,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let names = Names::new();
    // A live call is spoken by a voice in the cloud: an agent whose words stay off the cloud
    // (`cloud_speech` off) takes none.
    let kept_off = said["agent"].as_str().is_some_and(|agent| {
        app.fleet
            .directory()
            .named(agent)
            .is_some_and(|member| !member.record.speaks_to_cloud())
    });
    let desk = app.calls.clone();
    let called = desk.rings_light(&app, |rings, _, with, (out, _)| {
        // What is no paired phone is told so before anything of what it sent is looked at.
        if !caller.starts_with("device_") || !(with.world.device_ok)(&caller) {
            return Err(refusal(403, "live_auth"));
        }
        // Three things and no more: who is called, and the two names of the request. That
        // each of them is there, and well made, the rules of the call hold.
        if said.as_object().is_none_or(|fields| fields.len() != 3) {
            return Err(refusal(400, "live_request_invalid"));
        }
        if kept_off {
            return Err(refusal(409, CLOUD_SPEECH_OFF));
        }
        rings.user_call(
            // The call's model is chosen for the client that asks for it.
            (
                &caller,
                &said["agent"],
                crate::render_spec::client(&headers),
            ),
            (&said["request_id"], &said["client_nonce"]),
            with.known,
            &with.world,
            (with.new_id, names.minted(), with.at.now_ms),
            out,
        )
    });
    answered(called.await)
}

/// `POST /calls/ring/live/close`: the phone hangs up beside its socket. The call is retired
/// on its ring, and its session is told before the books are let go of.
async fn close(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let desk = app.calls.clone();
    let closed = desk.rings_light(&app, |rings, _, with, (out, _)| {
        let (answer, call_id) = rings.close(&caller, &said, &with.world, with.at.now_ms, out)?;
        let reason = text(&said, "reason");
        with.stops.borrow_mut().push((call_id, reason));
        Ok(answer)
    });
    answered(closed.await)
}

/// `POST /calls/ring/live/fallback`: the one switch of a live call to an ordinary one. The
/// call is retired for it and its session stopped; only when that has ended the opening
/// line is voiced and the ordinary call starts.
async fn fallback(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let desk = app.calls.clone();
    let claimed = desk.rings(&app, |rings, calls, with, (out, _)| {
        let claim = rings.switch(&caller, &said, (&*calls, &with.world), with.at.now_ms, out)?;
        if let Claim::Stop { call_id } = &claim {
            with.stops
                .borrow_mut()
                .push((call_id.clone(), "fallback".to_string()));
        }
        // Whose line is said when the ordinary call starts: the ring's agent, its opening.
        let named = text(&said, "call_id");
        let of_the_call =
            |ring: &&rings::Ring| ring.live.as_ref().is_some_and(|live| live.call_id == named);
        let ring = rings.rings().iter().find(of_the_call);
        Ok((
            claim,
            ring.map(|ring| (ring.session.clone(), ring.opening_line.clone())),
        ))
    });
    let (call_id, of_ring) = match claimed.await {
        Ok(Ok((Claim::Before(answer), _))) => return Json(answer).into_response(),
        Ok(Ok((Claim::Stop { call_id }, of_ring))) => (call_id, of_ring),
        Ok(Err(refused)) => return answered(Ok(Err(refused))),
        Err(unavailable) => return answered(Err(unavailable)),
    };
    let settled = desk.settled(&call_id).await;
    // Said in the agent's own voice, as the opening of any ring is.
    let voiced = match of_ring.and_then(|(session, line)| Some((app.member(&session)?, line))) {
        Some((member, line)) if settled => {
            let said = app.mouth.said_outside_a_turn(&member.record, &line);
            said.await
        }
        _ => None,
    };
    let voiced = voiced.map_or_else(String::new, |name| format!("/audio/{name}"));
    let switched = desk.rings(&app, |rings, calls, with, effects| {
        rings.switched(
            calls,
            (&caller, &said),
            (settled, &voiced),
            (with.roster, with.new_id),
            with.at,
            effects,
        )
    });
    answered(switched.await)
}

/// `GET /calls/ring/device`: whether this phone receives rings.
async fn receiving(State(app): State<App>, Extension(principal): Extension<Principal>) -> Response {
    let caller = match caller(&principal) {
        Ok(caller) => caller,
        Err(refused) => return refused.into_response(),
    };
    let unbound = unbound_alerts(&app.fleet.directory());
    let desk = app.calls.clone();
    let told = desk.read_rings_world(&app, |rings, world| {
        rings.receiving(&caller, world, unbound)
    });
    answered(told.await)
}

/// `POST /calls/ring/device` with `{receive_rings}`: a phone switches rings on or off for
/// itself alone.
async fn receive(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let (caller, said) = match ring_asked(&principal, &bytes) {
        Ok(asked) => asked,
        Err(refused) => return refused.into_response(),
    };
    let unbound = unbound_alerts(&app.fleet.directory());
    let desk = app.calls.clone();
    let switched = desk.rings_light(&app, |rings, _, with, (out, _)| {
        rings.receive(&caller, &said, (&with.world, unbound), with.at.now_ms, out)
    });
    answered(switched.await)
}

/// How many of the phones' push rows nobody is known to own: while there is one, a phone
/// that switched rings off may still be told of a ring through it.
fn unbound_alerts(directory: &Directory) -> usize {
    let rows = directory.push.active();
    rows.filter(|row| row.principal.is_empty()).count()
}


pub(super) fn routes(router: Router<App>) -> Router<App> {
    router
        .route("/calls/live", post(user_call))
        .route("/calls/ring/live", get(socket))
        .route("/calls/ring/live/close", post(close))
        .route("/calls/ring/live/fallback", post(fallback))
        .route("/calls/ring/device", get(receiving).post(receive))
}

