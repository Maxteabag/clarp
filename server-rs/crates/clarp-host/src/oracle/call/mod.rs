//! A call of the Oracle, on its socket (`GET /oracle/v2`).
//!
//! The rules of a call are the kernel's: the conversation between a phone and a voice
//! ([`clarp_kernel::oracle::conversation`]), the routing of what the user asked
//! ([`clarp_kernel::oracle::routing`]), the memory of the thread a call belongs to
//! ([`clarp_kernel::oracle::threads`]) and the tools of the fleet
//! ([`clarp_kernel::oracle::tools`]). Here is what a Host adds: who may open the socket and
//! how, one call a phone at a time, the voice and the router reached with the owner's key,
//! and one task that owns the conversation of a call and stands between its phone and its
//! voice. What takes time beside the talk (the router's thinking, a tool at work, a file
//! being written) is done apart and comes back to that task as something that happened, so
//! that sound goes both ways all the while.
//!
//! The voice is a provider's, reached over a socket of its own; the router is a provider's,
//! asked over the web. In a test both are stand-ins on this machine. The socket answers as
//! the Python Host's does (`oracle_live_stable.serve`).

mod pcm;
mod session;

use session::carried;
pub(super) use session::routes;
pub(crate) use session::zone_of_this_machine;

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};
use clarp_kernel::oracle::conversation::{
    Begin, Conversation, Hook, Ids, Now, Phoned, Strategy, Thread, Waiting, Wire,
};
use clarp_kernel::oracle::delegations::Delegation;
use clarp_kernel::oracle::handoffs::{self as handoff_rules, ToCall};
use clarp_kernel::oracle::routing::{self, Fed, Route, Step};
use clarp_kernel::oracle::threads::{self, Excerpt, Opened, Opening};
use clarp_kernel::oracle::voice::{self, Beginning};
use clarp_kernel::oracle::{self as rules, CONTACT_KEY, attention, phone, tools as tool_rules};
use clarp_kernel::python;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;

use super::memory::with_memory;
use super::upstream::{Dial, Upstream};
use super::{agents, delegations, handoffs, keep, router, tools};
use crate::calls::caller;
use crate::edge::{App, Principal};
use crate::ids;
use crate::library;
use crate::line::{self, ENDED_WELL, Heard, Line, Socket, Told};
use crate::owner::{self, OwnerFile};

/// What names the file of a vocabulary the owner prepared for the Oracle's contact: this
/// variable of the Host's environment, else the owner's own file
/// (`[openai] oracle_voice_context_file`).
const VOCABULARY_FILE: &str = "CLARP_ORACLE_VOICE_CONTEXT_FILE";
/// How long a call that a phone still has is given to end, when the phone opens another.
const TAKES_OVER_WITHIN: Duration = Duration::from_secs(3);
/// How long a phone may say nothing: it streams its microphone, and asks whether the Host
/// is there while that is paused.
const PHONE_IDLE: Duration = Duration::from_secs(30);
/// How often time is told to pass in a call.
const TICK: Duration = Duration::from_millis(250);
/// How long the voice is given to say that it took the end of the call.
const VOICE_ENDS_WITHIN: Duration = Duration::from_secs(2);
const HANDOFF_FILES: &str = "oracle-handoffs";

// ---- one call a phone ------------------------------------------------------------------

/// A call that is open: the way to tell it to stop once its session runs, and whether it
/// is ending.
#[derive(Default)]
struct Open {
    stop: Option<mpsc::UnboundedSender<()>>,
    closing: bool,
}

/// The calls of the Oracle that are open, by the phone each is of. A phone has one voice at
/// a time, whatever it speaks with ([`crate::calls`] keeps whose voices are taken).
#[derive(Default)]
pub struct Calls {
    open: Mutex<HashMap<String, Open>>,
    freed: Notify,
    gemini_failed: Mutex<Option<Instant>>,
}

impl Calls {
    /// Whether the second voice may be tried: it did not fail within the hold.
    pub(super) fn healthy(&self, hold: Duration) -> bool {
        let failed = self
            .gemini_failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let hold = hold.as_secs_f64();
        failed
            .is_none_or(|at| rules::gemini::healthy_for(at.elapsed().as_secs_f64(), Some(0.), hold))
    }
    pub(super) fn health(&self, well: bool) {
        *self
            .gemini_failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (!well).then(Instant::now);
    }
    fn open(&self) -> MutexGuard<'_, HashMap<String, Open>> {
        self.open
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A phone takes the voice of a call. One phone runs one client, so a call it still has
    /// is stale: a dead path, an app that was put away. That call is told to stop and waited
    /// for, for a while; one that is ending is only waited for. A voice that another kind of
    /// call has, or a call that is not under way yet, is left alone. `None`: the phone has a
    /// voice. Whoever is given the claim lets go of it ([`Claimed`]).
    async fn claim(&self, app: &App, principal: &str) -> Option<Claimed> {
        let deadline = Instant::now() + TAKES_OVER_WITHIN;
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            freed.as_mut().enable();
            if app.calls.claim_voice(app, principal).await {
                self.open().insert(principal.to_string(), Open::default());
                return Some(Claimed {
                    app: app.clone(),
                    principal: principal.to_string(),
                });
            }
            match self.open().get_mut(principal) {
                Some(held) if held.closing => {}
                Some(held) => {
                    held.stop.as_ref()?.send(()).ok();
                }
                None => return None,
            }
            tokio::time::timeout_at(deadline, freed).await.ok()?;
        }
    }

    /// The session of a call runs: from now on a later call of the phone can end it.
    fn runs(&self, principal: &str, stop: mpsc::UnboundedSender<()>) {
        if let Some(held) = self.open().get_mut(principal) {
            held.stop = Some(stop);
        }
    }

    /// The call is ending by itself: a later call of the phone waits for it, and does not
    /// tell it to stop.
    fn closing(&self, principal: &str) {
        if let Some(held) = self.open().get_mut(principal) {
            held.closing = true;
        }
    }
}

/// A phone's claim on the voice of a call: let go of when the request is done with, however
/// that comes about, also where no socket was opened for it. From that moment the call is
/// ending, and a later call of the phone waits for the voice to be free.
struct Claimed {
    app: App,
    principal: String,
}

impl Drop for Claimed {
    fn drop(&mut self) {
        let (app, principal) = (self.app.clone(), std::mem::take(&mut self.principal));
        app.oracle.calls.closing(&principal);
        tokio::spawn(async move {
            app.oracle.calls.open().remove(&principal);
            app.calls.release_voice(&principal).await;
            app.oracle.calls.freed.notify_waiters();
        });
    }
}

// ---- what a phone asks a call with -----------------------------------------------------

/// What a phone asked its call with, as the Host takes it.
struct Asked {
    transcription_language: Option<String>,
    strategy: Strategy,
    /// The Oracle's contact for this call, where there is one.
    contact: String,
    thread_id: Option<String>,
    fresh: bool,
    /// Its phone takes handoffs: the call can be put through to an agent.
    handoff: bool,
    /// The handoff this call is the way back of, when it is one.
    handoff_id: String,
    /// What the owner prepared of names and words for this call's contact, where a file of
    /// it is named: what the voice is told them from.
    vocabulary: Option<Value>,
}

/// As much of a file as may be read of it: its bytes, of which there are one more than
/// `most` where the file is larger. `None`: there is no such file to read.
fn read_at_most(path: &std::path::Path, most: u64) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut held = Vec::new();
    let file = std::fs::File::open(path).ok()?;
    file.take(most + 1).read_to_end(&mut held).ok()?;
    Some(held)
}

/// The text a vocabulary was taken from, at the path its file names it by: its bytes, or
/// nothing where the path is not whole, names no file, or names one too large to be such a
/// text.
fn bound_text(path: &str) -> Option<Vec<u8>> {
    let path = std::path::Path::new(path);
    if !path.is_absolute() || !path.is_file() {
        return None;
    }
    let held = read_at_most(path, voice::VOCABULARY_TEXT_MOST)?;
    (held.len() as u64 <= voice::VOCABULARY_TEXT_MOST).then_some(held)
}

/// The vocabulary the owner prepared for the contact of a call, read now: nothing where no
/// file of one is named. `Err`: why there is no call, in the words a phone is told: a file
/// that is named and is not as it must be for this contact refuses the call.
async fn vocabulary(app: &App, contact: &str) -> Result<Option<Value>, String> {
    let owners = OwnerFile::new(app.config.speech_keys.clone());
    let contact = contact.to_string();
    let read = move || {
        let named = std::env::var(VOCABULARY_FILE).ok();
        let named = named.filter(|path| !path.is_empty()).or_else(|| {
            let file = owners.read()?;
            owner::text_at(&file, &["openai", "oracle_voice_context_file"])
        });
        let Some(path) = named else {
            return Ok(None);
        };
        let most = voice::VOCABULARY_FILE_MOST as u64;
        let Some(file) = read_at_most(std::path::Path::new(&path), most) else {
            return Err(voice::NO_VOCABULARY.to_string());
        };
        voice::prepared(&contact, &file, bound_text).map(Some)
    };
    let read = tokio::task::spawn_blocking(read).await;
    read.unwrap_or_else(|_| Err(voice::NO_VOCABULARY.to_string()))
}

impl Asked {
    /// Reads what a call is asked with. `Err`: why it cannot be a call, in the words a
    /// phone is told.
    async fn read(app: &App, query: &[(String, String)], managed: bool) -> Result<Self, String> {
        let identity = clarp_oracle::parse_call_identity_query(query)?;
        let strategy = match identity.strategy_name.as_deref() {
            None => Strategy::Operator,
            Some(one) => {
                Strategy::named(Some(one)).ok_or("Unsupported Oracle delegation strategy")?
            }
        };
        // The central profile delegates to the primary contact. It has no
        // personal operator credential. Announce the effective mode to the phone.
        let strategy = if managed {
            Strategy::DirectContact
        } else {
            strategy
        };
        let (contact, let_go) = {
            let directory = app.fleet.directory();
            let kept = directory.setting(CONTACT_KEY).unwrap_or("");
            let agents = agents(&directory);
            match strategy {
                Strategy::Operator => {
                    let (contact, let_go) =
                        rules::contact_of_a_call(kept, &json!(identity.oracle_session), &agents);
                    let contact = if contact.is_empty() {
                        rules::INTERNAL_PRIMARY_SESSION.to_string()
                    } else {
                        contact
                    };
                    (contact, let_go)
                }
                Strategy::DirectContact => {
                    let (contact, let_go) = rules::contact_of_a_direct_call(
                        kept,
                        &json!(identity.oracle_session),
                        &agents,
                    );
                    let contact = match contact {
                        Ok(contact) => contact,
                        Err(rules::NO_CONTACT_CHOSEN) => {
                            rules::INTERNAL_PRIMARY_SESSION.to_string()
                        }
                        Err(why) => return Err(why.to_string()),
                    };
                    (contact, let_go)
                }
            }
        };
        if let_go {
            // A contact that names no agent any more is let go, as when it is asked for.
            if let Err(why) = keep(app, CONTACT_KEY, String::new()).await {
                app.fleet.unkept("setting", why.message());
            }
        }
        // What the owner prepared for this contact is read before anything else is asked
        // of the call: a file that is not as it must be is told first.
        let vocabulary = vocabulary(app, &contact).await?;
        let options = clarp_oracle::parse_call_options_query(query, phone::handoff_id)?;
        Ok(Self {
            transcription_language: options.transcription_language,
            strategy,
            contact,
            thread_id: options.thread_id,
            fresh: options.fresh,
            handoff: options.handoff,
            handoff_id: options.handoff_id,
            vocabulary,
        })
    }
}

/// `GET /oracle/v2`: the socket of a call of the Oracle. A phone with all rights opens it,
/// one call at a time; the thread the call goes on in is taken and the voice is reached
/// before the socket is opened, so that a call that cannot be is refused in plain words.
async fn socket(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<Vec<(String, String)>>,
    headers: axum::http::HeaderMap,
    socket: Socket,
) -> Response {
    if !socket.asked() {
        return line::refused(StatusCode::UPGRADE_REQUIRED, "WebSocket upgrade required");
    }
    let Ok(owner) = caller(&principal) else {
        let words = "Oracle v2 requires full-device authentication";
        return line::refused(StatusCode::UNAUTHORIZED, words);
    };
    let (choice, access) = super::voice_plan(&app, &app.fleet.directory());
    let dial = match access.selected(&choice) {
        Err(()) => return line::refused(StatusCode::FORBIDDEN, "Cloud voice unavailable"),
        Ok(Some(lease)) => Dial::Managed(lease),
        Ok(None) => {
            let Some(key) = app.ears.key("openai") else {
                let words = "Oracle v2 needs an OpenAI key on this Host";
                return line::refused(StatusCode::SERVICE_UNAVAILABLE, words);
            };
            Dial::Personal { key, choice }
        }
    };
    let asked = match Asked::read(&app, &query, matches!(dial, Dial::Managed(_))).await {
        Ok(asked) => asked,
        Err(why) => return line::refused(StatusCode::BAD_REQUEST, &why),
    };
    if matches!(dial, Dial::Managed(_))
        && app
            .fleet
            .directory()
            .by_session(&asked.contact)
            .is_some_and(|member| !member.record.speaks_to_cloud())
    {
        return line::refused(
            StatusCode::FORBIDDEN,
            "Cloud speech disabled for this contact",
        );
    }
    let Some(claimed) = app.oracle.calls.claim(&app, &owner).await else {
        return line::refused(StatusCode::CONFLICT, "An Oracle session is already active");
    };
    // The name of this connection: the thread of the call is its own under it.
    let token = ids::hex(16);
    let key = dial.router_key();
    let (thread_id, voice) = match reached(&app, (&owner, &token), &asked, dial).await {
        Ok(reached) => reached,
        Err((status, why)) => return line::refused(status, why),
    };
    let call = Call {
        binary_audio: pcm::requested(&headers),
        owner,
        token,
        thread_id,
        key,
        asked,
    };
    socket.open(move |line| async move {
        carried(&app, line, voice, call).await;
        drop(claimed);
    })
}

/// The thread a call goes on in is taken for its connection, and its voice is reached.
/// `Err`: what the phone is answered instead of a call, and in which words.
async fn reached(
    app: &App,
    (owner, token): (&str, &str),
    asked: &Asked,
    dial: Dial,
) -> Result<(String, Upstream), (StatusCode, &'static str)> {
    const UNAVAILABLE: (StatusCode, &str) =
        (StatusCode::BAD_GATEWAY, "Oracle v2 upstream unavailable");
    let new_id = format!("oracle-{}", ids::hex(16));
    let now_ms = app.clock.now_ms();
    let opened = with_memory(app, |memory| {
        let opening = Opening {
            owner,
            contact: &asked.contact,
            thread_id: asked.thread_id.as_deref(),
            connection: token,
            fresh: asked.fresh,
            new_id: &new_id,
        };
        memory.open(&opening, now_ms)
    });
    let thread_id = match opened.await {
        Ok(Ok(thread_id)) => thread_id,
        Ok(Err(why)) => return Err((StatusCode::BAD_REQUEST, why)),
        Err(_) => return Err(UNAVAILABLE),
    };
    let voice = Upstream::open(
        app,
        dial,
        asked.strategy == Strategy::DirectContact,
        asked.transcription_language.as_deref(),
    )
    .await
    .ok_or(UNAVAILABLE)?;
    if asked.contact == rules::INTERNAL_PRIMARY_SESSION
        && super::ensure_internal_primary(app).await.is_err()
    {
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Oracle primary agent unavailable",
        ));
    }
    Ok((thread_id, voice))
}

// ---- the session of a call -------------------------------------------------------------

/// What a call is: whose, on which connection, in which thread, and what it was asked with.
struct Call {
    binary_audio: bool,
    owner: String,
    token: String,
    thread_id: String,
    key: Option<String>,
    asked: Asked,
}

/// What a conversation tells the two sides of its call, in its order.
#[derive(Default)]
struct Said(Vec<Output>);
enum Output {
    Voice(Value),
    Phone(Value),
    Hook(Hook),
}

impl Wire for Said {
    fn hook(&mut self, hook: Hook) {
        self.0.push(Output::Hook(hook));
    }
    fn voice(&mut self, said: Value) {
        self.0.push(Output::Voice(said));
    }

    fn phone(&mut self, said: Value) {
        self.0.push(Output::Phone(said));
    }
}

/// Something that was done apart from the talk, for the routing that waits for it.
enum Came {
    /// The user may have been quiet for long enough.
    Quiet,
    /// What the router answered; nothing where it did not.
    Answer(Option<Value>),
    /// Where the file of where a request came from was written; nothing where it was not.
    Written(Option<String>),
    /// What came of a tool.
    Done(tools::Done),
}

/// How a call ended.
enum Ending {
    /// The phone went away; or the thread of the call is another call's now.
    Left,
    /// The voice ended it, or went away.
    VoiceGone,
    /// A later call of the same phone took its place: the voice is let go without a word.
    Replaced,
}
