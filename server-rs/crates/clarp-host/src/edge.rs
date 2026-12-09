//! The edge: what the apps say to the Host over HTTP, in the contract's words.
//!
//! A handler here does three things: reads the request, asks the fleet or an agent, and writes
//! the answer in the types of `clarp-protocol`. It holds no state of its own and decides
//! nothing about an agent.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::extract::{
    ConnectInfo, DefaultBodyLimit, Extension, MatchedPath, Path, Query, Request, State,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use clarp_actor::conversation::Which;
use clarp_actor::{ByHand, ImportedRow, Steered, TakenOver};
use clarp_kernel::activity::Leases;
use clarp_kernel::addressed;
use clarp_kernel::contacts::{self, Launch};
use clarp_kernel::control::Control;
use clarp_kernel::conversation::{Message, Sender};
use clarp_kernel::coordination;
use clarp_kernel::helpers;
use clarp_kernel::jobs::{Job, JobCommand};
use clarp_kernel::journal::Reworded;
use clarp_kernel::kept_portraits::{self, Portrait};
use clarp_kernel::presence::Presence;
use clarp_kernel::python;
use clarp_kernel::request_body;
use clarp_kernel::trust::{self, FailureLimiter};
use clarp_kernel::turn::{Admission, Origin};
use clarp_ports::blobs::Blobs;
use clarp_ports::clock::Clock;
use clarp_protocol::requests::{CreateAgentRequest, SendRequest, SessionRequest, StopRequest};
use clarp_protocol::responses::{SelectResponse, SendResponse, StopResponse};
use clarp_protocol::server_info::{
    Capabilities, ClientCompatibility, Compatibility, Contract, LocalConnection, ServerInfo,
};
use futures_util::StreamExt as _;
use futures_util::future::Either;
use futures_util::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;

use crate::VERSION;
use crate::agent::Unavailable;
use crate::config::Config;
use crate::fleet::{AgentRecord, Directory, FleetHandle, Member, NotMade};
use crate::hub::{Hub, Published};
use crate::pairing::{self, Device, Scope};
use crate::pusher::Pusher;
use crate::revisions::Revisions;
use crate::tools::{self, ToolAnswer, ToolCall};
use crate::{apps, ids, joblog, library, media, peers, plans, push, roster, wire};

// Route groups that stand on their own, each with its `routes()`: the first slices of this
// file, on their way to becoming features of their own where they are optional.
mod agents;
mod auth;
mod caches;
mod commands;
mod conversation;
mod devices;
mod events;
mod jobs;
mod make_agent;
mod server_info;
mod turn_queue;

// What the sliced sections offer the rest of the Host is still reached at `crate::edge::...`
// (`Principal`, `ApiError`'s callers, ...), each item with the visibility it has in its file.
pub(crate) use agents::*;
pub use auth::*;
pub use caches::*;
pub(crate) use commands::*;
use conversation::*;
use events::*;
pub use make_agent::*;
pub(crate) use server_info::*;

pub(crate) use devices::{
    IssueRequest, active_devices, issue_pairing, public_devices, revoke_pairing,
};

/// What this desk keeps, declared once (`kept.rs`): the chat each client last opened, read by key alone (one
/// for every client that ever opened one, and none is listed), judged as the object it reads.
pub(crate) const KEPT: &[crate::kept::Kind] = &[crate::kept::Kind::book(
    OPENED,
    crate::kept::Key::Plain,
    crate::kept::fits::<serde_json::Map<String, Value>>,
)
.when_read()];

/// The contract this Host speaks: the Python Host's number on the day this was written. What
/// this Host does not have yet is absent from `FEATURES`, which is how an app learns it.
pub const HOST_CONTRACT: u64 = 241;
pub const MIN_IOS_CONTRACT: u64 = 1;

/// The features of the contract this Host has, each with the contract number that
/// introduced it (the Python Host's `FEATURE_CONTRACTS`): the apps gate on a feature being
/// listed, some on it being listed with its number. A feature is listed here when everything
/// it names is built and held to the Python Host; what is half there is not listed.
const CHIP: &str = "live_activity_push";
const SEATS: &str = "hotseat_desk";

/// The features this Host has now: all of [`FEATURES`], without what it cannot do as it is
/// set up.
fn features(app: &App) -> impl Iterator<Item = &'static (&'static str, u64)> {
    let seats = app.seats.told() && !crate::seats::turned_off(app);
    let actions = app.config.accounts == clarp_kernel::recovery::Accounts::Select && seats;
    let chip = app.chip.pushes();
    let fcm = app.android.configured();
    let skills = crate::managed_skills::keeps(&app.config);
    let search = app.config.modules.search_enabled();
    FEATURES.iter().filter(move |(feature, _)| {
        (*feature != CHIP || chip)
            && (!matches!(*feature, SEATS | "hotseat_desk_read_status") || seats)
            && (*feature != "hotseat_desk_actions" || actions)
            && (*feature != "backend_auth" || crate::logins::sign_in::keeps(app))
            && (!matches!(*feature, "push_fcm" | "live_activity_fcm") || fcm)
            && (*feature != "managed_skills" || skills)
            && (!matches!(*feature, "message_search" | "search_positions") || search)
            && app.features.advertises(feature)
    })
}

pub const FEATURES: &[(&str, u64)] = &[
    // What agents make and ask: the library, the inbox, requests and every way they end.
    // `GET /attention/inbox`: what agents made, a page at a time.
    ("attention_index", 2),
    // A failed turn says itself as every app draws it: `error` on the `/log` row that tells
    // it, on the live turn and on `agent-activity`, with a stable code, one sentence in
    // Norwegian and English, the actions that fit and the tool's raw words
    // (`docs/turn-errors.md`).
    ("turn_error_explained", 220),
    // `POST /turn-retry`: the message of a failed turn sent again, now, at a time, or after
    // the conversation was made shorter.
    ("turn_retry", 220),
    ("artifact_summary_v1", 73),
    // `GET /agents/snapshot` and `GET /artifacts` carry a weak `ETag` per caller, and
    // `If-None-Match` with it is answered 304 (issue 805).
    ("list_etags", 181),
    // Render specs: a small form drawn by the app from a closed catalog, answered once; a
    // spec only for an exact client name at its minimum. Contract 111 adds per-client
    // negotiation and administrator export while retaining the original feature number.
    ("render_spec", 102),
    ("render_spec_v2", 133),
    ("render_spec_answered_button", 138),
    ("flat_artifact_responses", 1),
    ("artifacts", 1),
    // What an agent publishes: `POST /media`, an agent's gallery, a file fetched whole and
    // in parts.
    ("media", 1),
    ("media_manage", 113),
    // A report: a page of HTML an agent hands its user, served behind its policy; what it
    // was, version by version; and the origins its page may reach.
    ("html_reports", 19),
    ("html_report_revisions", 49),
    ("html_form_network", 59),
    ("html_form_events", 51),
    ("html_form_reply_audio", 50),
    ("form_answer_rows_hidden", 131),
    // Background jobs, and a cancel that names the run it means.
    ("background_jobs", 1),
    ("provider_background_tasks", 24),
    ("diagnostics", 1),
    ("client_events_kept", 146),
    ("stalled_turn", 149),
    ("agent_state", 156),
    // Pairing codes and devices with tokens of their own.
    ("pairing", 1),
    // Calls: the Host's record of who is in a phone's call, on hold and on the floor
    // (`/calls`, the `group-call` event, `call_id` of a send; `docs/group-calls.md`).
    ("group_calls", 60),
    // Rings: an agent calls its owner, and answering starts a call in which the agent's
    // opening line is heard first (`/calls/ring`, the `agent-ring` event and push;
    // `docs/agent-rings.md`). The ring whose line is said, and not the one that listens
    // first.
    ("agent_rings", 64),
    ("ring_answer_grace", 150),
    // A ring held as a live voice call: placed with what its producer says of an event,
    // answered with a grant, and held on a socket of its own between the phone and a voice
    // (`conversation_mode: agent_live_v1`, `GET /calls/ring/live`, its close and its switch).
    ("agent_ring_live", 71),
    // A phone switches rings off for itself (`/calls/ring/device`).
    ("agent_ring_device_optout", 72),
    ("agent_ring_listen_first", 74),
    ("call_transcription_policy", 74),
    // The user calls an agent that takes calls live (`POST /calls/live`; `call_mode` of an
    // agent in the list).
    ("agent_call_live", 76),
    ("agent_live_call_mode", 151),
    // The Oracle: the voice a user speaks with hands-free. Its calls of the second kind
    // (`GET /oracle/v2`, with what `GET /oracle/status` says of them) and the work it hands
    // to agents (`/oracle/delegations`); who its contact is (`/oracle/contact`); a call in
    // which everything goes to the contact; a call that goes on in the thread of its owner
    // and contact, or begins anew; and the cues of sound a call plays. Its calls of the
    // first kind are not built, and the status says so. A call is put through to an agent
    // and back (`oracle_handoff`; `docs/oracle-handoff.md`). Its second voice is Gemini Live.
    ("oracle", 1),
    ("oracle_contact", 7),
    ("oracle_direct_contact", 8),
    ("oracle_context_memory", 9),
    ("oracle_earcons", 15),
    ("oracle_handoff", 22),
    ("oracle_gemini_voice", 36),
    ("oracle_internal_primary", 231),
    // The chip a phone shows of the fleet on its lock screen is kept current by pushes
    // (`POST /devices/live-activity`; `docs/live-items.md` §8). Listed only by a Host that
    // can reach an activity: one with a relay and an account of its own there.
    (CHIP, 45),
    // `POST /turn-queue/resume`.
    ("turn_queue_resume", 7),
    // The heartbeat: the owner's settings, an agent's switch and cadence, and the turn an
    // idle agent that asked for it is given (`/heartbeat/settings`, `/agent-heartbeat`).
    ("heartbeat", 1),
    // A running turn as items that appear, grow and settle: `live` events on `/events?live=`
    // and `GET /live` (`docs/live-items.md`).
    ("live_items", 42),
    // A settled turn can be folded from the conversation alone: every row a turn writes
    // carries the turn's trace, what the agent said its phase, the turn's last row how the
    // turn ended, and a tool an interrupted turn cut off reads `interrupted`.
    ("log_turn_summary", 47),
    // Plans with goals: `/task-plan`, `/task-plans`, `/task-plan/action`.
    ("durable_task_goals", 21),
    // Native Codex goals, with a persistent app-server lane only while the goal needs it.
    ("agent_goals", 5),
    // Goals kept current by the Goal keeper: `plan.goal.updater` beside the owner's own
    // checkpoint, `plan.updater`, a criterion set aside, a paused goal's step that keeps
    // its place.
    ("goal_ledger", 52),
    ("goal_updater", 96),
    // A receipt for everything the keeper did with a goal: `plan.updater.last_receipt`,
    // `receipts` on the keeper's runs, `clarp-goal receipts`.
    ("goal_keeper_receipts", 97),
    // A goal older than the keeper's first look back is read from its start once, and a
    // goal that has stalled says so, by a rule.
    ("goal_keeper_stalled", 98),
    ("background_job_cancel_generation", 23),
    // A send that says it came from the desk is not pushed to the phone.
    ("desktop_send_quiet_push", 27),
    ("push_fcm", 88),
    ("agent_live_fcm", 94),
    ("live_activity_fcm", 95),
    ("decision_lifecycle", 28),
    // A session the owner names (`[agents] decision_on_behalf_sessions`) answers a request in his
    // place, in its own turn: the Host knows the turn by the token it gave it (`turn_identity.rs`).
    ("decision_on_behalf", 79),
    // A quiet agent (a janitor) never reaches its owner by itself: its row says so, its turns tell
    // nobody, and it is in none of the lists the roster's members make.
    ("quiet_agents", 56),
    // An agent nobody named takes a free contact of its tool's pool or one minted for it
    // (`POST /agents` with `auto_contact` or `mint_contact`), and a running agent is given one
    // (`POST /agent-assign`). A minted contact has no picture here yet: a Python Host with
    // pictures off or no key mints the same contact without one and lists this all the same.
    ("auto_contact_minting", 85),
    // A Stop says who stopped the agent and why, an agent's own turn known by its token; and a
    // turn nothing runs is repaired, which here gives nothing back: nothing can be busy with
    // no process behind it (`controls.rs`).
    ("turn_slot_repair", 61),
    ("text_input_requests", 29),
    ("artifact_pins", 38),
    // `POST /devices` takes a phone's own grant, and the Host pushes by it.
    ("push_grants", 39),
    // Agents that make agents: who made an agent, how a helper's work stands
    // (`/agent-helper-state`), and what an agent's row says of the ones it made.
    ("helper_agents", 13),
    ("helper_state_backend", 152),
    ("claude_subagent_cells", 14),
    // An agent forks itself into helpers that start from its conversation and each get a
    // task (`POST /agents/<session>/fork`). Each child starts from the conversation as
    // words (`fork: seed`): a tool's own copy of a conversation is not made here yet.
    ("agent_fork", 41),
    ("agent_creation_details", 1),
    // `GET /agents/snapshot?include_archived=0` and `GET /agents/archived`.
    ("snapshot_without_archived", 82),
    // `DELETE /devices` and `GET /devices/push-tokens`.
    ("push_unregister", 93),
    ("launch_directories", 1),
    // An agent's row says that its tool's account is used up (`backend_quota`), and the apps
    // are told to read the rows again when that changes (`agent-roster`, `backend-quota`):
    // for Codex by what Codex writes of its account and by a turn that failed for a usage
    // limit, for Claude by what Claude Code says as it runs. No provider is asked.
    ("backend_quota", 3),
    // A tool signed in and out from an app (`/backend-auth/login`, `/login-code`, `/logout`).
    // Listed only by the Host that keeps the machine's tools (`--accounts select`): every
    // other refuses the change.
    ("backend_auth", 1),
    // The desk of the machine's account seats (`GET /hotseat/desk`): every saved account of
    // the agents' tools with its windows, its state and its clocks, read with the owner's
    // own tool when an app asks for a reading. Listed only by a Host that was told the tool.
    (SEATS, 84),
    ("hotseat_desk_actions", 86),
    ("hotseat_desk_read_status", 148),
    // How the account seats stand as they were last read (`GET /hotseat/status`,
    // `clarp.hotseat-status/1`): served from what was kept, nothing read for it. Listed by
    // every Host, as there: the strict answer of a Host without the owner's tool says so.
    ("accounts_hotseat", 78),
    ("account_harness_metadata", 147),
    // Signing OpenCode and DeepSeek in to their providers of models from an app
    // (`/harness-providers`); with it an app lists every harness's login
    // (`/backend-auth?harnesses=all`). A change is made only by a Host that keeps this
    // machine's tools (`--accounts select`); any other refuses it in words.
    ("harness_model_providers", 75),
    ("transcription", 1),
    // What an agent says aloud (`/tts/providers`, `/voices`, `/voice-catalog`,
    // `/voice-preview`, the clips): five built-in engines, among them Google's Chirp 3 HD
    // voices and its refusal of an old adapter that took its id. Custom speech adapters are
    // not run here (docs/differences.md).
    ("tts", 1),
    ("controller_narration", 8),
    ("controller_actions", 63),
    ("remote_action", 1),
    ("tts_provider_google", 69),
    ("tts_google_id_guard", 70),
    // The clips of a reply, to play it again (`GET /clips/message`).
    ("message_audio_replay", 1),
    // The use of a tool explained in plain words (`POST /tool-explanations`): by a template,
    // by what was learned (`GET /tool-explanations/stats`), or by the model of the janitor
    // that explains, each with its source and, asked for, its provenance; the owner's
    // setting (`/tool-explanations/settings`), off here until the owner turns it on.
    ("tool_explanations", 1),
    ("tool_explanation_sources", 10),
    ("tool_explanation_stats", 20),
    ("tool_explanation_setting", 43),
    // How speech in is set from an app (`/transcription-providers`): the Host's language,
    // an agent's own language or set of up to three, an agent's own engines in the order
    // they are tried, Google's Chirp 3 among them; and the chat a recording is for, the one
    // its client names (`X-Transcription-Session`), else the one it last opened. Another
    // engine for long recordings is not built here (docs/differences.md).
    ("transcription_language", 31),
    ("transcription_agent_language", 32),
    ("transcription_agent_language_set", 53),
    ("transcription_session_header", 33),
    ("transcription_agent_engine", 34),
    ("transcription_agent_engine_fallback", 37),
    ("transcription_google_chirp", 35),
    // What a Host's janitors run: a scheduled task (`scheduled-prompt`), and the adaptive
    // interval every run of an interval ends with (worked, idle, failed; `cadence`).
    ("janitor_scheduled_tasks", 58),
    ("janitor_adaptive_intervals", 57),
    // A turn that fails is told: `interrupted` with its reason, its message and the
    // provider's own words, a row under its message, and `account_plan`.
    ("turn_failure_reason", 54),
    // Where the owner is (`/location`, an agent asks for it) and an event an agent asks to
    // be put in the owner's calendar (`/calendar/request`).
    ("location", 1),
    ("calendar", 1),
    // An agent whose user is with another raises its hand (`/herald/settings`).
    ("herald", 1),
    // How the agents speak: the owner's personalities and the humanness of a spoken reply.
    ("personalities", 1),
    // The skills kept installed for the tools (`/managed-skills`): listed only by a Host that
    // keeps them, one started with `--accounts select` and a tree of skills.
    ("managed_skills", 1),
    ("agent_portraits", 1),
    ("voice_humanness", 46),
    // The router of spoken messages (`/orchestrator/*`).
    ("orchestrator", 1),
    // Helpers and background processes counted apart, and one job's detail
    // (`GET /background-jobs/<id>`).
    ("background_process_detail", 16),
    // OpenCode's and DeepSeek's efforts, model by model.
    ("opencode_model_efforts", 25),
    // `GET /status` `runtime`: true of this Host, where nothing is drained: a turn lives in
    // its shim across a restart of the Host (docs/differences.md).
    ("runtime_drain_status", 62),
    // A quiet stream of events is sent a heartbeat as an event of its own, which EventSource
    // shows (`event: heartbeat`).
    ("sse_heartbeat", 44),
    // A work label that outlived the work behind it is retired: a job nobody can be asked
    // after goes stale and then is lost, a helper that sits idle has reported, and an idle
    // agent's own label older than two hours is taken back. The label checker among the
    // janitors is made here and does not run (docs/differences.md).
    ("stale_work_labels", 17),
    // The Host's own terminal (`GET /server-terminal`, a socket): a login shell in the
    // home of whoever the Host runs as, for the administrator and a device of full scope.
    ("server_home_terminal", 48),
    // What a user send's delivery is, on `GET /log` and its feed (`delivery_*`), and the
    // `delivery-updated` hint: in the in-process mode, the Host owning its turns itself.
    ("send_delivery_state", 81),
    ("chat_view", 145),
    // In Conversation view, an agent the owner names (`[conversation_forks]`, the snapshot's
    // `conversation_fork`) answers at once through a fork of its session while its own works
    // for other agents (issue 718). `GET /log` rows say which session they came from
    // (`session_id`) and the conversation, which a fork or a relaunch never changes.
    ("conversation_fork", 153),
    ("helper_ended_unreported", 155),
    ("agent_api_status", 154),
    // `POST /agent-transit`: an agent moves to another tool with its conversation.
    ("agent_backend_transit", 158),
    // A move carries the tools the agent used and what they gave back, and attached files as
    // their paths: what an app says is carried (issue 720).
    ("agent_backend_transit_tools", 161),
    ("agent_backend_transit_queue", 202),
    ("agent_backend_transit_account_wait", 203),
    ("agent_backend_transit_checkpoint", 204),
    ("agent_backend_transit_recorded_checkpoint", 205),
    // An agent can move to Muse Code (`muse`) with its conversation: the tool's row of
    // `GET /agent-model-options` says `available` instead of `not_supported`, and the move
    // writes a session of its own the agent's next turn resumes.
    ("agent_backend_transit_muse", 229),
    // The `turn` object of a row that closes a turn that did not complete carries `reason`:
    // the Host's sentence of why it ended (issue 729).
    ("turn_end_reason", 162),
    // The prompt a goal's owner is woken with is an automated row (`automation_kind` `goal`,
    // text "Goal check-in"), in the queue as well, and is not edited there (owner, 23 Nov).
    ("goal_wake_quiet", 163),
    // In a turn for another agent that the user wrote into, a note that answers the user gives
    // the live turn back to the agents (a `turn` op, `audience` `agents`) and a later message of
    // the user's gives it back to the user; what the agent writes after such a note is the
    // agents' from the first read on, so nothing is shown and then hidden (rule FU, by place).
    ("turn_audience_returns", 164),
    // A backend `agy-acp`: Antigravity driven over the Agent Client Protocol (`agy acp`),
    // beside `agy`, with its program, sign-in, models and conversations (`runs_through`).
    ("backend_agy_acp", 165),
    ("antigravity_acp_only", 217),
    // A turn whose conversation no longer fits its model fails as `prompt_too_long`, its own
    // kind, which says to compact the conversation or start a new one; never tried again.
    ("prompt_too_long", 166),
    // Before an agent's account is used up, its row says that it is near a limit
    // (`backend_quota` with `state` `near`, `used_percentage`, `window`, `resets_at` and
    // `failover`): from four fifths of the five hours and nine tenths of the week, and only
    // where no other seat of its tool would take its turn (`clarp_kernel::quota_near`). The
    // apps are told when it appears, changes or clears (`agent-roster`, `backend-quota`).
    ("backend_quota_near", 167),
    // A message the user sends to a busy `agy-acp` agent is offered to its running turn, as
    // one to a busy Claude agent is: read into it, or answered as a turn of its own in the
    // same process, and otherwise run after it.
    ("agy_acp_steering", 168),
    // The user's messages that wait behind a turn go to the tool together, in order and
    // numbered, as one turn when it starts; a queue item and the event it joined with say
    // `read_together` while a turn runs that cannot take it (owner, 23 Nov 2026).
    ("queued_read_together", 169),
    // A Codex agent can be bound to a model provider of its own (`codex_home`,
    // `codex_provider` on `POST /agents` and `POST /agent-provider`): its turns run in that
    // Codex home and on that provider only, and fail as `provider_mismatch` otherwise. An
    // agent's `cloud_speech` keeps its words from speech providers in the cloud.
    ("codex_own_provider", 170),
    // A turn is over when its tool says so in its own end line (Claude Code's `result`,
    // Grok's end, Codex's `turn.completed`), not when its process exits a moment later: its
    // `turn.ended_at_ms`, `worked_ms` and the agent's state say that line. The next
    // turn is launched once the process is gone (`clarp_actor::lingering`, issue 750).
    ("turn_over_at_answer", 172),
    // A turn whose agent's folder is gone fails at once, never tried again, as the kind
    // `folder_missing`, with a sentence that names the folder (issue 758).
    ("folder_missing", 173),
    // The conversation view only grows: a reply enters `view=conversation` once what it is can
    // no longer change (other words or a message read into the turn come next, or the turn
    // ends), each answer to each message of the user's stays there, and no row ever leaves it
    // (`clarp_actor::conversation::anchors`, issue 745).
    ("conversation_view_grows", 174),
    // An answer is spoken only when its send asks for it (`synthesize_audio: true`), on every
    // tool and for every sender: a send that says nothing is answered in text, a person's
    // too, and its tool is not told how to speak. A person's words in a call are speech, as
    // before (owner, 24 Nov 2026). A reword and a Send now take the app's setting now in
    // place of the waiting message's, and an answer to a request is spoken when it asks.
    ("spoken_when_asked", 171),
    // The usage warnings know the pool of seats: an agent's row says that its tool's account
    // is used up only where no seat of the tool's pool would take its turn (`failover`), with
    // the soonest moment a seat regains room; `GET /backend-usage` gives each tool with a pool
    // a summary of it (`pool`: seats, with room, the one in use, the next one, the next reset);
    // a hard limit (`provider-limit`) is not told while a seat would take the turn, and a turn
    // that waits for an account shows the pool's reset.
    ("quota_pool", 176),
    // The owner's settings of lanes from his apps: `GET /lane-settings` gives each tool's
    // switch, the count and memory all lanes share, the idle time and what the lanes hold now
    // (an agent's tools may read it too); `POST /lane-settings` changes them with the owner's
    // token only, in the Host's `config.toml`, and every app is told
    // (`lane-settings-updated`, issue 779).
    ("lane_settings", 178),
    // The lanes' limits follow the memory the machine has free (issue 792): `GET /lane-settings`
    // says `limits` (`"auto"`, the default, or `"fixed"`), `reserve_percent`, `ceiling`, and in
    // `held` what the machine has free, what auto keeps free of new lanes and what is left
    // (`available_mb`, `reserve_mb`, `room_mb`); `POST` sets any of them.
    ("lane_auto_limits", 180),
    // `transcript-updated` says the head revision and conversation the row has. An
    // `agent-roster` event about one agent of the kind `helper-state`, `mute-changed`,
    // `chat_view` or `agent-transit` (as a change of backend begins) carries `fields`, the
    // fields of the agent's snapshot row its change moved, as the row has them; a helper's
    // also carries `parent` with the maker's `fields` that its helpers decide. An app patches
    // its rows and reads nothing (`crate::roster_fields`, issue 809).
    ("roster_fields", 182),
    // `GET /agents/{session}` answers one agent's row exactly as `GET /agents/snapshot` has
    // it, for an event about one agent that does not carry its change (issue 809).
    ("agent_row", 183),
    // The live turn carries `read_rows`: the rows of the messages read into it as it ran, so a
    // client puts its working line below a message steered into it (issue 808).
    ("live_read_rows", 185),
    // A person's send never waits behind a turn that is not a person's: that turn makes way at
    // once, and the agent is left a note to take it up again (issue 839).
    ("owner_preempts", 187),
    // A `limited` turn says what it waits for, as a word an app keys on rather than its words:
    // `waits_for` `"network"` or `"quota"` (the only usage limit), in `live_activity`,
    // `agent-activity` and `agent-state`'s `detail` (issue 834). Hosts of contracts 188 to 193
    // also said `"machine"`, for a start held for the machine's pressure; no turn is held for it
    // from 194 (`lanes_live`).
    ("waits_for", 188),
    // A message's `/log` row read into a turn other than its own carries `read_into`, that
    // turn's trace (its `turn_id`) and number, from its first revision: the row alone tells a
    // message read into the running turn from one that waits (issue 845).
    ("read_into", 189),
    // A turn whose process something outside the Host ended with a signal fails as the kind
    // `ended_from_outside`, in the Host's words with the signal, never as the tool's failure,
    // never tried again (issue 829).
    ("ended_from_outside", 190),
    // A failed turn names its failure's kind (`ended_from_outside`, `usage_limit`, `auth`, ...)
    // as `kind` on the `turn` object of the row that closes it, and as `failure_kind` on the
    // `/log` row that says why it failed, so an app tells a turn ended from outside from the
    // tool's error without reading words (issue 829).
    ("failure_kind", 191),
    // The owner's send to an agent whose running turn is not a person's is read into that turn
    // where its tool takes it now (Claude Code, agy-acp, a Codex turn on its lane): nothing is
    // cut, and from its reading on the turn is the owner's in his chat. Only where it cannot be
    // steered does the turn make way (`owner_preempts`, issue 839).
    ("owner_steers", 192),
    // An agent's tools need not present the administrator's token (#795): with the token of the
    // agents' tools they read `GET /agents/snapshot`, `/attention/inbox` and `/turn-queue`
    // (through bound privacy, as the turn they present), and `clarp-admin persona create`,
    // `portrait add|select` and `agent archive` act for the agent of a verified turn and its
    // own helpers. Outside a turn a tool finds that token in `tools.toml`, which install-host
    // writes beside `config.toml`. A call with the administrator's token from no app and no
    // turn is named in the Host's log, as is one in the owner's mode (`X-Clarp-Owner-Mode`).
    ("tools_owner_free", 193),
    // `GET /lane-settings` says `live` (the lanes that live, per tool, busy and idle) and
    // `cold_starts_last_hour` (the turns that started their tool anew, per tool), as it has since
    // 186, and nothing of the machine's pressure: no turn waits for it (the owner, 25 Nov 2026).
    // `turn_pressure_admission`, its thresholds and `held_for_pressure` are gone.
    ("lanes_live", 194),
    // How a message was read into a turn other than its own: `read_into.at` on its `/log` row,
    // and `read_rows_at` beside the live turn's `read_rows`, `start` (with the turn's own
    // message, in the prompt it started with) or `steer` (as it ran). A message read at the
    // start splits none of the turn's work (issue 859).
    ("read_into_at", 195),
    // `GET /search?q=` (and `clarp-admin search`): the rows of every conversation the caller
    // may read that have the words, newest first, paged, from an index kept as rows change,
    // `partial` while older history is still being read into it (issue 803).
    ("message_search", 196),
    // The live turn says whether its tool takes a message of the owner's into it now
    // (`steerable`, also on `GET /turn-queue`). `POST /turn-queue/<id>/steer` reads one of the
    // owner's waiting messages into it now, older ones first; `POST /turn-queue/<id>/take-over`
    // has one take over a running turn: the turn ends as stopped for a newer message and that
    // message runs next; the queue is not held (issue 867).
    ("queue_steer", 197),
    // `GET /events?gzip=1` with `Accept-Encoding: gzip` sends the stream gzipped, one gzip stream
    // flushed at each event, so each event is read the moment it comes and what the events
    // repeat is sent once (issue 879). Without `gzip=1` the stream goes plain, as before.
    ("events_gzip", 198),
    // `GET /events?rows=1`: a `transcript-updated` carries `rows_from` (the head the previous one
    // of the same conversation told) and, to such a connection, the rows above it (`rows`,
    // `rows_latest`) where they are at most 20 and 16 KB and read within 200 ms (issue 879).
    ("events_rows", 199),
    // Any agent puts any agent away or takes it back (`clarp-admin agent archive [--restore]`,
    // from its own verified turn), not only itself and its own helpers (the owner, 26 Nov 2026).
    // An agent that is away says who put it there: `archived_by` on its row, on the answer and
    // on the `archive-changed` event; each archive and restore is a line in the Host's log.
    ("archive_by_anyone", 200),
    // On `/events?compact=1`, a resume that missed events, and a connection that fell behind
    // (which is then not cut off), is told so first (`agent-roster` with `resync`, `truncated`, `skipped`)
    // and given only the newest `transcript-updated` of each chat and `agent-activity`
    // of each agent of what it missed, the rest as before; such a connection without
    // `Last-Event-ID` is given no replay. Without `compact=1` all is as before (issue 882).
    ("compact_resume", 201),
    // Every agent row says whether the agent can answer now, and if not why and until when:
    // `availability {state, text, since_ms, back_at_ms, queue_ahead, last_alive_ms}`, live as an
    // `agent-roster` event of kind `availability`; and every event stream is sent one
    // `host-updating` before the Host stops (`crate::availability`, issue 918).
    ("agent_availability", 206),
    // `GET /events?rows=1&rows_automated=0|1&rows_coordination=auto`: the carried rows are read
    // with the reader's own `/log` options, echo `/log`'s coordination fields (`rows_coordination`,
    // `hidden_after`), and are not carried where the chat's visibility changed since the
    // connection's last rows of it; one read per event and set of options (issue 928).
    ("events_rows_options", 207),
    // What the owner's Send does while the agent works, one setting of the Host's for every app
    // (issue 920): `GET /send-settings` says `while_busy` (`steer`, the default, `after_turn` or
    // `take_over`), `POST /send-settings` changes it and every app is told
    // (`send-settings-updated`). `POST /send` takes `while_busy`: for the owner's own send while
    // a turn runs, read in, wait for the turn, or stop it and run next; where the turn cannot
    // take words at all, `steer` stops it instead. The answer says `while_busy` (what was done)
    // and, where that is not what was asked, `fallback` with the chip's line.
    ("send_while_busy", 208),
    // `GET /events?live_change=1` says its `stream_id` first (a `stream` event), and
    // `POST /events/{stream_id}/live` from the token that opened it changes the chats it follows;
    // the stream says `live-changed` where the change takes effect (issue 892).
    ("events_live_change", 209),
    // `GET /host/start` says which run of the Host answers (`instance`) and how far its start has
    // come (`stage`: `starting`, `agents`, `started`). The Host answers `/server-info`,
    // `/host/start`, `/events` (a call's ring once the calls are recovered) and a named agent's
    // `/log` and `/live` from the first moment of its start, the last two from what the agent's
    // log committed until it is open; an owner's plain `/send` once it is kept on disk, any
    // other once its agent is open (in a call once `started`), the roster once every agent's row is read or open, everything else once
    // `started`: a request is held, never refused. An installer holds an install good once the
    // run that answered says `started` (issue 935).
    ("host_start_readiness", 210),
    // A helper reads `running` while a helper below it, at any depth and not put away, works,
    // and its own state again once the last of them stops; its makers count it as working
    // meanwhile, and each helper above one that starts or stops is told by a `helper-state`
    // event of its own (issue 936).
    ("helper_state_below", 211),
    // `GET /events?chat_previews=1&visible=...` sends, of every chat not both followed and on
    // screen, an `agent-roster` of kind `preview` with its list fields at most every 5 s in
    // place of its transcript, activity, state and status lines; `POST /events/{id}/live`
    // sets `visible` with `live` (issues 905 and 913).
    ("events_chat_previews", 212),
    // The owner's optional visible first acknowledgment for a newly started text turn.
    ("text_turn_ack", 214),
    // Provider-attributed OpenCode turn accounting and OpenRouter's own key usage.
    ("opencode_provider_usage", 215),
    // The local tools token reaches HTTP routes with the agent's own identity and privacy.
    ("agent_token_api", 216),
    // `GET /search` with `session=` says how many rows of that chat match (`total`); with
    // `positions=1` also where each stands, oldest first (`positions`, the newest 2000), for a
    // bar in the chat that steps from match to match.
    ("search_positions", 218),
    // The chat list's line of a message is what it holds, never its Markdown: an agent row's
    // `last_message_preview`, a notification's `preview_parts`, a kind and its values each app
    // words in the user's language, and `GET /log` carries the chat's line too.
    ("chat_preview_parts", 219),
    ("host_health_metrics", 221),
    ("oracle_eleven_realtime", 224),
    ("oracle_eleven_norwegian_transcription", 224),
    // The owner's notifications per event (`clarp_kernel::notify_events`): `GET` and
    // `POST /notification-settings` (one choice per event and per agent, kept on the Host,
    // told as `notification-settings-changed`; `call` is the ring switch), `event`, `alert` and
    // `message_id` on `user-notification`, the events `failed`, `job_done` and
    // `helper_report`, and `POST /chat-read` (`chat-read`, and a silent `read` push that takes
    // a chat's notifications down, also when a chat is opened or a request ends).
    ("notification_events", 227),
    // `undo_ms` on a resolve or a form submit holds the answer from the agent so that the user
    // can take it back: `undoable`/`undo_until` while held, `POST /decisions/{id}/undo` and
    // `POST /artifacts/{id}/submissions/{submission_id}/undo`, also of a queued message the
    // agent has not started.
    ("decision_undo", 228),
    // An approval takes the user's own words (`answer: {"text"}`), told to the agent as no
    // approval; approval rows say `allow_custom_text: true`.
    ("approval_custom_text", 228),
    // `POST /decisions/{id}/match`: what a spoken answer to a request means
    // (`contract/fixtures/decision-voice-match.json`).
    ("decision_voice_match", 228),
    // `POST /agent-snooze` keeps a chat's `snoozed_until` epoch-ms deadline on the Host across
    // every app, clears it on expiry or a new agent message, and broadcasts `agent-roster`
    // `snooze-changed` (issue #871).
    ("chat_snooze", 234),
    // A helper's chat holds the turns other agents give it as its conversation: in its `/log`
    // a turn another agent started has its prompt and its answers in `view=conversation`,
    // anchored as a user's turn's are, its audience still the agents'
    // (`clarp_actor::conversation::in_conversation_view`, issue 745).
    ("helper_conversation", 175),
    // An agent's row of `GET /agents/snapshot` says `helper_chat: true` where its chat was a
    // helper's, whatever its role is now; a move takes it along, so a moved helper's chat keeps
    // the turns other agents gave it (issue 777).
    ("helper_chat", 177),
    // The words of an agent bound to a model provider of its own are read by its owner, by
    // itself and the agents bound as it is, and by the agents its owner lets in (`readers`);
    // every other agent, another Host and a tool that cannot say whose turn it is is refused
    // (403 `bound_conversation`), given rows and events blank (`words_withheld`), and given
    // that a message of it came, not its words. An agent asks for a reader on a card
    // (`crate::bound_privacy`, issue 751).
    ("bound_privacy", 179),
    // A Stop in one sentence for people, built from what it left: the answer to `POST /stop`
    // says it as `text`, and the agent's activity (snapshot, `agent-activity`) and the Stop's
    // `agent-state` detail as `stop_text`, so every app shows the same line (issue 811).
    ("stop_receipt_text", 184),
    // `&px=64|128|256` on the address of an agent's or a persona's picture, its own or one
    // this Host ships (`/static/avatars/`, `/static/janitor-avatars/`), gives a square JPEG
    // of it made once and kept; an address with the picture's current `v` may be kept by
    // whoever fetched it.
    ("avatar_thumbnails", 160),
    ("waited_send_order", 115),
    // GET /turn-queue reads the same priority order the mailbox dispatches.
    ("queue_user_first", 118),
    // What the user's last compaction of an agent did, on its row (`last_compaction`).
    ("compaction_outcome", 107),
    ("voice_profile", 109),
    ("voice_pool", 123),
    ("voice_for_helpers", 135),
    ("cross_origin_read", 139),
    ("peer_snapshot", 140),
    ("voice_provider_maps", 122),
    ("speech_outcome", 109),
    ("pairing_identity", 114),
    ("previous_server_ids", 144),
    ("hidden_coordination", 120),
    ("coordination_working_state", 124),
    ("agent_moved", 125),
    // An `agy-acp` agent can be bound to an isolated Antigravity profile and provider of its own
    // (`agy_home`, `agy_provider` on `POST /agents` and `POST /agent-provider`): its turns run
    // with isolated `--gemini-dir`, `--app-data-dir`, `--disable-telemetry`, and validated
    // `provider.toml` credentials, failing closed as `provider_mismatch` and protected by
    // `bound_privacy`.
    ("agy_own_provider", 230),
    // Per-contact lossless session history and fresh/compacted session rotation:
    // `GET /agents/{session}/sessions`, `GET /agents/{session}/sessions/{history_id}`,
    // `POST /agents/{session}/sessions/new` (`mode: "fresh" | "compacted"`),
    // `POST /agents/{session}/sessions/{history_id}/restore`, and
    // `DELETE /agents/{session}/sessions/{history_id}`.
    ("contact_session_history", 232),
    // Host module manifest: top-level sorted `modules` array on `GET /server-info` advertising
    // enabled canonical module IDs (`[modules]` preset/enable/disable in `config.toml`).
    ("module_manifest", 233),
    // Pending decision IDs and counts embedded on agent snapshot rows with caller-specific
    // bound-privacy visibility (issue 934).
    ("snapshot_pending_decisions", 235),
    // Byte-budgeted `GET /log?...&budget=1` pages (256 KiB page cap, >128 KiB preview rows cut
    // to 16 KiB with `truncated: true` and `full_bytes`) plus `GET /log-row?session=&id=` (issue 881).
    ("log_budget", 236),
    // Model-accurate `context_window` across all backends, non-Claude `context_tokens`, and
    // full per-window `account_quota` on snapshot rows and `GET /live` (issue 869).
    ("agent_context_quota", 237),
    // Opt-in incremental delta responses on `GET /agents/snapshot?after_revision=N` and
    // `GET /background-jobs?after_revision=N` with `removed` IDs and `full: true` fallback (issue 890).
    ("snapshot_delta", 238),
    ("background_jobs_delta", 238),
    // Structured git diff inspection (`GET /agents/{session}/diff`) and line-comment submission
    // (`POST /agents/{session}/diff-comments`) for an agent's worktree (issue 872).
    ("review_diff", 239),
    // Helper turn token/cost rollups onto launching parent `/log` turns and daily per-agent cost
    // summary via `GET /agents/{session}/cost` (issue 903).
    ("turn_helper_cost", 240),
    // Read-only conversation forks across Claude, Codex, OpenCode/DeepSeek, and Grok (issue 891).
    ("multi_backend_conversation_forks", 241),
    ("teams", 1),
];

/// After this long without an event, a stream is sent a heartbeat.
const HEARTBEAT: Duration = Duration::from_secs(10);

/// Everything a handler can reach.
#[derive(Clone)]
pub struct App {
    pub capture: Arc<crate::diagnostics::Capture>,
    pub client_events: Arc<crate::client_events::Desk>,
    pub controller_actions: Arc<crate::controller_actions::Desk>,
    pub calendar_receipts: Arc<crate::calendar::Receipts>,
    pub form_event_writer: Arc<tokio::sync::Mutex<()>>,
    /// Held while the owner's notification choices change, through any route that changes them
    /// (`crate::notify_settings`): one change at a time, each with a version of its own.
    pub notification_writer: Arc<tokio::sync::Mutex<()>>,
    /// Held by a change to the skills this Host keeps installed, from its reading of the
    /// tools' folders to its keeping of the chosen list.
    pub skill_links: Arc<tokio::sync::Mutex<()>>,
    pub config: Arc<Config>,
    /// The optional features this Host was composed with at boot, from its `[modules]`.
    pub features: Arc<crate::features::HostFeatureRegistry>,
    /// What makes and reads the token each turn is given, which tells whose turn calls.
    pub turns: Arc<crate::turn_identity::Signer>,
    pub hub: Arc<Hub>,
    pub fleet: FleetHandle,
    pub clock: Arc<dyn Clock + Send + Sync>,
    /// Which Host this is, for an app that knows several.
    pub server_id: String,
    pub previous_server_ids: Vec<String>,
    /// The numbers for changes the whole Host counts in one row.
    pub revisions: Arc<Revisions>,
    /// The way to the phones that are not listening.
    pub pusher: Pusher,
    pub android: Arc<crate::fcm::Sender>,
    pub android_chip: Arc<crate::android_chip::Desk>,
    /// The desks that have said their user sits at them: no phone is paged meanwhile.
    pub desks: Arc<Mutex<Presence>>,
    /// The bytes of the files agents publish.
    pub blobs: Arc<dyn Blobs>,
    pub gallery: crate::gallery::Writer,
    /// What the apps have reported of themselves: whether one is in front, and touched.
    pub activity: Arc<Mutex<Leases>>,
    /// The engines that listen: what turns a clip of speech into text.
    pub ears: Arc<crate::heard::Ears>,
    /// The one that speaks, and where the clips of what agents say aloud are.
    pub mouth: Arc<crate::voice::Mouth>,
    /// The pictures agents are shown with.
    pub faces: Arc<crate::faces::Faces>,
    /// The calls: who is in each phone's call, on hold, and has the floor.
    pub calls: Arc<crate::calls::Desk>,
    /// The chip a phone shows of the fleet on its lock screen, and what keeps it current.
    pub chip: Arc<crate::chip::Chip>,
    /// The prompts agents are sent at set times.
    pub schedules: Arc<crate::schedules::Desk>,
    pub teams: Arc<clarp_teams::Desk>,
    /// The heartbeat: its settings, and what is remembered of each agent it wakes.
    pub heartbeat: Arc<crate::heartbeat::Desk>,
    /// The janitors: what is kept of each agent that has a job of maintenance.
    pub fallbacks: Arc<crate::model_fallbacks::Desk>,
    pub janitors: Arc<crate::janitors::Desk>,
    /// The router of spoken messages: what it decided, and what it holds.
    pub router: Arc<crate::router::Desk>,
    /// The explainer of the use of tools: what it learned, and what waits for its model.
    pub explain: Arc<crate::explain::Desk>,
    pub experience: Arc<crate::experience_watch::Signals>,
    /// The Oracle's desk: its contact and the voice it speaks with are read and written in turn.
    pub oracle: Arc<crate::oracle::Desk>,
    /// The Goal keeper: its own state of the goals it keeps, and its receipts.
    pub keeper: Arc<crate::keeper::Desk>,
    /// The Quota keeper: when it looks next, and its receipts.
    pub label_checker: Arc<crate::label_checker::Desk>,
    pub quota_keeper: Arc<crate::quota_keeper::Desk>,
    /// The turns that started their tool anew in the last hour, which every agent counts in.
    pub cold_starts: Arc<crate::cold_starts::ColdStarts>,
    /// How far this Host's start has come: what a request waits for (issue 935).
    pub start: Arc<crate::start::Readiness>,
    /// The audio bookkeeper: what was seen of clips, written down or not yet.
    pub audio: Arc<crate::audio::Desk>,
    /// What the tools said is left of their accounts.
    pub limits: Arc<crate::quota::Desk>,
    /// The desk of the machine's account seats, as the owner's own tool says them.
    pub seats: Arc<crate::seats::Desk>,
    pub pools: Vec<Arc<crate::pool::Service>>,
    /// What the tools were last found to have of models, for an app's picker.
    pub models: Arc<crate::models::Shelf>,
    /// The sign-ins of the tools started from an app, where this Host keeps the tools.
    pub sign_ins: Arc<crate::logins::sign_in::Desk>,
    /// What the door keeps count of: who failed to say who they are, and whose right to
    /// speak was taken away.
    pub door: Arc<Door>,
    /// The relay a phone reaches this Host through, when it has one.
    pub connector: Arc<crate::connector::Connector>,
    /// The index the conversations are searched in (`GET /search`).
    pub search: Arc<crate::search::Desk>,
    /// Resumable interactive terminal sessions kept across transient disconnects.
    pub terminals: Arc<crate::terminal::Registry>,
    /// Pre-serialized `/agents/snapshot` cache for owner/device reads, keyed by fleet/view/config
    /// state so unchanged polls answer 304 or cached `Bytes` without re-serializing all rows.
    pub snapshot_cache: Arc<SnapshotCache>,
    /// Pre-serialized `/artifacts` and `/attention/inbox` cache for owner/device reads.
    pub library_cache: Arc<crate::library::LibraryCache>,
    /// Pre-serialized `/log` response cache for settled chats on owner/device reads.
    pub log_cache: Arc<LogCache>,
    /// Idempotency ledger for retried `/tools/run` write invocations (issue 884).
    pub tool_calls: Arc<crate::tools::CallLedger>,
}

// ---- the caches of the read routes: `edge/caches.rs` ----

/// What the door keeps count of.
pub struct Door {
    failures: Mutex<FailureLimiter>,
    identity_reads: Mutex<FailureLimiter>,
    since: std::time::Instant,
    /// The devices whose right to speak was taken away, told to the streams they have open.
    revoked: tokio::sync::broadcast::Sender<String>,
}

impl Default for Door {
    fn default() -> Self {
        Self {
            failures: Mutex::default(),
            identity_reads: Mutex::new(FailureLimiter::new(
                trust::IDENTITY_READS_MOST,
                trust::FAILURES_WINDOW_S,
                trust::FAILURE_SOURCES_MOST,
            )),
            since: std::time::Instant::now(),
            revoked: tokio::sync::broadcast::channel(64).0,
        }
    }
}

impl Door {
    /// Invalid authentication and pairing attempts spend the same failure budget.
    fn refused(&self, source: &str, too_many: &str) -> Option<Response> {
        self.spend(&self.failures, source, too_many)
    }

    /// An identity read spends only its own budget.
    fn identity_refused(&self, source: &str) -> Option<Response> {
        self.spend(&self.identity_reads, source, "too many identity reads")
    }

    fn spend(
        &self,
        budget: &Mutex<FailureLimiter>,
        source: &str,
        too_many: &str,
    ) -> Option<Response> {
        let now = self.since.elapsed().as_secs_f64();
        let wait = budget
            .lock()
            .unwrap_or_else(|held| held.into_inner())
            .failure(source, now);
        (wait > 0).then(|| {
            let mut refused =
                ApiError::new(StatusCode::TOO_MANY_REQUESTS, too_many).into_response();
            if let Ok(wait) = HeaderValue::from_str(&wait.to_string()) {
                refused.headers_mut().insert(header::RETRY_AFTER, wait);
            }
            refused
        })
    }

    /// An answer that goes on for as long as its asker listens, ended when the device that
    /// asked loses its right to speak.
    fn until_revoked(&self, device_id: String, answer: Response) -> Response {
        let mut revoked = self.revoked.subscribe();
        let gone = async move {
            loop {
                match revoked.recv().await {
                    Ok(revoked) if revoked == device_id => return,
                    Ok(_) => {}
                    // What was missed may have been this device: the stream ends, and a
                    // device that may still speak opens it again.
                    Err(RecvError::Lagged(_)) => return,
                    Err(RecvError::Closed) => std::future::pending::<()>().await,
                }
            }
        };
        let (head, body) = answer.into_parts();
        let body = body.into_data_stream().take_until(Box::pin(gone));
        Response::from_parts(head, axum::body::Body::from_stream(body))
    }
}

/// Whose failure a request's failure is: put on every request, for a handler that counts
/// failures of its own (a pairing code that is none).
#[derive(Debug, Clone)]
pub struct Asker {
    pub source: String,
}

/// A request that cannot be met, as the Python Host says it: a status with `{"error": ...}`,
/// or, on the one route where the Python Host does so, with plain text.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    error: String,
    body: ErrorBody,
}

#[derive(Debug)]
enum ErrorBody {
    Message,
    Plain,
    Retryable,
    /// A value under `error`, as in a render spec's refusal.
    Detail(Box<Value>),
    /// The complete JSON response, as in a moved-agent refusal.
    Custom(Box<Value>),
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, error: impl Into<String>) -> Self {
        Self {
            status,
            error: error.into(),
            body: ErrorBody::Message,
        }
    }

    /// An error the caller is told it may ask again for (`"retryable": true` beside `error`), as
    /// the Python Host answers a turn's identity it could not look up.
    pub(crate) fn retryable(status: StatusCode, error: impl Into<String>) -> Self {
        Self {
            body: ErrorBody::Retryable,
            ..Self::new(status, error)
        }
    }

    /// An error whose `error` is this value; `error` says it in words, for a tool.
    pub(crate) fn detailed(status: StatusCode, error: impl Into<String>, detail: Value) -> Self {
        Self {
            body: ErrorBody::Detail(Box::new(detail)),
            ..Self::new(status, error)
        }
    }

    /// An error answered with this whole body; `error` says it in words, for a tool.
    pub(crate) fn custom(status: StatusCode, error: impl Into<String>, body: Value) -> Self {
        Self {
            body: ErrorBody::Custom(Box::new(body)),
            ..Self::new(status, error)
        }
    }

    /// The status this error is answered with.
    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    /// Why, in words.
    pub(crate) fn message(&self) -> &str {
        &self.error
    }

    pub(crate) fn plain(status: StatusCode, text: impl Into<String>) -> Self {
        Self {
            body: ErrorBody::Plain,
            ..Self::new(status, text)
        }
    }
}

/// A JSON body field read as text, as in the Python Host's R146 reader.
pub(crate) fn body_text<'a>(
    body: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<&'a str, ApiError> {
    match body.get(field).filter(|value| python::truthy(value)) {
        None => Ok(""),
        Some(Value::String(text)) => Ok(python::strip(text)),
        Some(_) => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            format!("{field} must be text"),
        )),
    }
}

impl From<Unavailable> for ApiError {
    fn from(unavailable: Unavailable) -> Self {
        use clarp_kernel::agent::Refusal;
        let body = match unavailable.1 {
            Some(Refusal::Moved(mark)) => json!({
                "ok": false, "error": unavailable.0, "moved_to": mark.to, "moved_at": mark.at,
            }),
            Some(Refusal::AlreadyMoved(mark)) => json!({
                "ok": false, "error": unavailable.0,
                "detail": format!("already moved to {} ({})", mark.to.host, mark.to.id), "moved": mark,
            }),
            _ => return Self::new(StatusCode::SERVICE_UNAVAILABLE, unavailable.0),
        };
        Self {
            body: ErrorBody::Custom(Box::new(body)),
            ..Self::new(StatusCode::CONFLICT, unavailable.0)
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self.body {
            ErrorBody::Message => {
                (self.status, Json(json!({ "error": self.error }))).into_response()
            }
            ErrorBody::Plain => {
                let kind = [(header::CONTENT_TYPE, "text/plain")];
                (self.status, kind, self.error).into_response()
            }
            ErrorBody::Retryable => {
                let body = json!({ "error": self.error, "retryable": true });
                (self.status, Json(body)).into_response()
            }
            ErrorBody::Detail(detail) => {
                (self.status, Json(json!({ "error": *detail }))).into_response()
            }
            ErrorBody::Custom(body) => (self.status, Json(*body)).into_response(),
        }
    }
}

impl App {
    /// The agent with this session name, when the Host has one.
    pub(crate) fn member(&self, session: &str) -> Option<Arc<Member>> {
        self.fleet.directory().by_session(session).cloned()
    }

    /// The agent or the janitor with this session name: for what is read of either. A
    /// janitor is looked at and not spoken to.
    pub(crate) fn anyone(&self, session: &str) -> Option<Arc<Member>> {
        self.fleet.directory().anyone(session).cloned()
    }

    /// The anonymous internal Oracle primary agent if `key` matches its session or agent id.
    pub(crate) fn oracle_internal_named(&self, key: &str) -> Option<Arc<Member>> {
        self.fleet.directory().oracle_internal_named(key).cloned()
    }
}

pub fn router(app: App) -> Router {
    Router::new()
        .route("/server-info", get(server_info))
        .route("/host/start", get(host_start))
        .route("/message-tool-details", get(tool_details))
        .route("/agents/snapshot", get(snapshot))
        .route("/agents", post(create_agent))
        .route("/agents/{session}", get(one_agent).delete(remove_agent))
        .route("/agents/{session}/cost", get(agent_cost))
        .route("/agents/{session}/diff", get(agent_diff))
        .route("/agents/{session}/diff-comments", post(agent_diff_comments))
        // A whole conversation arrives in one request.
        .route("/agents/import", post(import_agent))
        .route("/log", get(log))
        .route("/log-row", get(log_row))
        .route("/agent-conversations", get(crate::pairs::list))
        .route("/search", get(crate::search::route))
        .route("/events", get(events))
        .route("/events/{stream_id}/live", post(change_live))
        .route("/send", post(send))
        .route("/agent-moved", post(crate::agent_moved::set))
        .route("/agent-chat-view", post(crate::chat_view::set))
        .route(
            "/agent-coordination",
            post(crate::hidden_coordination::set_chat),
        )
        .route(
            "/coordination-settings",
            get(crate::hidden_coordination::get).post(crate::hidden_coordination::set),
        )
        .route(
            "/lane-settings",
            get(crate::lane_settings::get).post(crate::lane_settings::set),
        )
        .route(
            "/send-settings",
            get(crate::send_settings::get).post(crate::send_settings::set),
        )
        .route(
            "/notification-settings",
            get(crate::notify_settings::get).post(crate::notify_settings::set),
        )
        .route("/chat-read", post(crate::notify_settings::chat_read))
        .route("/agent-notes", post(crate::coordination::agent_note))
        .route("/orchestrator/route-delegation", post(route_delegation))
        .route("/stop", post(stop))
        .route("/repair-slot", post(repair_slot))
        .route("/select", post(select))
        .route("/tools/run", post(run_tool))
        .merge(jobs::routes())
        .merge(turn_queue::routes())
        .merge(devices::routes())
        .merge(apps::routes())
        .merge(crate::heard::routes())
        .merge(library::routes().layer(middleware::from_fn_with_state(app.clone(), library::texts)))
        .merge(media::routes())
        .merge(plans::routes())
        .merge(crate::native_goal_routes::routes())
        .merge(push::routes())
        .merge(peers::routes())
        .merge(roster::routes())
        .merge(crate::calls::routes())
        .merge(crate::chip::routes())
        .merge(crate::compact::routes())
        .merge(crate::session_history::routes())
        .merge(crate::turn_retry::routes())
        .merge(crate::schedules::routes())
        .merge(crate::heartbeat::routes())
        .merge(crate::forks::routes())
        .merge(crate::launch_directories::routes())
        .merge(crate::router::routes())
        .merge(crate::past::routes())
        .merge(crate::connector::routes())
        .merge(crate::personas::routes())
        .merge(crate::portrait_generation::routes())
        .merge(crate::managed_skills::routes())
        .merge(crate::contacts::routes())
        .merge(crate::places::routes())
        .merge(crate::calendar::routes())
        .merge(crate::models::routes())
        .merge(crate::agent_transit::routes())
        .merge(crate::usage::routes())
        .merge(crate::files::routes())
        .merge(crate::screens::routes())
        .merge(crate::vocabulary::routes())
        .merge(crate::terminal::routes())
        .merge(crate::listening::routes())
        .merge(crate::voice::routes())
        .merge(crate::voices::routes())
        .merge(crate::web_app::routes())
        // The routes of the optional features this Host was composed with at boot
        // (`features/`): a feature that is off has none, and its paths answer 404.
        .merge(app.features.routes())
        // Every route's answer passes the guard of the words of agents bound to a provider of
        // their own, by the class it has there (issue 751).
        .route_layer(middleware::from_fn_with_state(
            app.clone(),
            crate::bound_privacy::guard,
        ))
        // What is no route of this Host, by its path or by its method, is answered as the
        // Python Host answers it: to whoever may ask at all.
        .fallback(no_route)
        .method_not_allowed_fallback(no_route)
        // Cached metadata responses (`/agent-model-options`, `/harness-providers`, `/backend-usage`)
        // with exact mutation/file/epoch invalidation and ETag 304 support.
        .layer(middleware::from_fn_with_state(app.clone(), hot_route_cache))
        // A request waits until the start has come as far as it needs (issue 935): liveness at
        // once, the agents' rows once every agent is open, the rest once the start is done.
        .layer(middleware::from_fn_with_state(
            app.clone(),
            crate::start::door,
        ))
        .layer(middleware::from_fn_with_state(app.clone(), looked_at_only))
        .layer(middleware::from_fn(json_body))
        .layer(middleware::from_fn_with_state(app.clone(), authorize))
        .layer(middleware::from_fn(declared_framing))
        // The snapshot and the artifact list carry a tag of their answer for its reader, and
        // a client that holds it gets a 304 (issue 805); after the guards, before the packer.
        .layer(middleware::from_fn(crate::tagged::layer))
        // What every route answers whole goes gzipped to a client that takes it (issue 805),
        // after every guard has made it what it is.
        .layer(middleware::from_fn(crate::packed::layer))
        // Around the packer, so a request's recorded duration includes packing its answer.
        .layer(middleware::from_fn_with_state(
            (app.capture.clone(), app.clock.clone()),
            crate::diagnostics::request,
        ))
        .with_state(app)
}

/// The controls of a chat, by their paths: what is asked of an agent a person speaks to.
const CHAT_CONTROLS: [&str; 24] = [
    "/send",
    "/turn-retry",
    "/stop",
    "/select",
    "/focus",
    "/compact",
    "/repair-slot",
    "/agent-voice",
    "/agent-llm",
    "/agent-mcp",
    "/agent-provider",
    "/agent-heartbeat",
    "/agent-archive",
    "/agent-mute",
    "/agent-snooze",
    "/agent-rename",
    "/agent-assign",
    "/agent-portraits",
    "/agent-portrait-generation",
    "/agent-schedules",
    "/agent-goal",
    "/agent-goal/pause",
    "/agent-goal/resume",
    "/agent-goal/clear",
];

fn body_refusal(status: StatusCode, message: &str, close: bool) -> Response {
    let mut response = (status, Json(json!({"error":message}))).into_response();
    if close {
        response
            .headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("close"));
    }
    response
}

pub(crate) fn too_large(close: bool) -> Response {
    body_refusal(
        StatusCode::PAYLOAD_TOO_LARGE,
        request_body::TOO_LARGE,
        close,
    )
}

/// This listener speaks HTTP/1. A transfer-coded request has no declared
/// size to admit before reading. Refuse it even when the route needs no body.
async fn declared_framing(request: Request, next: Next) -> Response {
    if request.headers().contains_key(header::TRANSFER_ENCODING) {
        return body_refusal(StatusCode::BAD_REQUEST, "bad json", true);
    }
    next.run(request).await
}

async fn json_body(request: Request, next: Next) -> Response {
    use tower::{Layer, ServiceExt};
    let path = request.uri().path();
    let Some(limit) = request_body::limit(request.method().as_str(), path) else {
        return next.run(request).await;
    };
    let Some(value) = request.headers().get(header::CONTENT_LENGTH) else {
        // Python's JSON reader treats a missing length as an empty object.
        // Never consume bytes that have no admitted length.
        let (parts, _) = request.into_parts();
        return next
            .run(Request::from_parts(parts, axum::body::Body::from("{}")))
            .await;
    };
    let Some(length) = value.to_str().ok().and_then(|s| s.parse::<u64>().ok()) else {
        return body_refusal(StatusCode::BAD_REQUEST, "bad json", true);
    };
    // A malformed query may be part of the raw path. Log only the router's own route.
    let family = |request: &Request| {
        request.extensions().get::<MatchedPath>().map_or_else(
            || "/unmatched".to_owned(),
            |route| request_body::family(route.as_str()),
        )
    };
    match request_body::admission(length, limit) {
        request_body::Admission::Refuse { close } => {
            eprintln!(
                "requestBodyTooLarge family={} bytes={length}",
                family(&request)
            );
            if close {
                return too_large(true);
            }
            // Drain small refusals so an HTTP/1 client can receive the answer
            // and reuse the connection. Never attempt to parse discarded bytes.
            let complete = axum::body::to_bytes(request.into_body(), length as usize)
                .await
                .is_ok_and(|b| b.len() as u64 == length);
            return too_large(!complete);
        }
        request_body::Admission::LogLarge => {
            eprintln!(
                "requestBodyLarge family={} bytes={length}",
                family(&request)
            )
        }
        request_body::Admission::Accept => {}
    }
    // Downstream Bytes and Json extractors receive the admitted body under
    // the same cap, including a control inspected by the janitor middleware.
    DefaultBodyLimit::max(limit)
        .layer(next)
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {})
}

/// A janitor is looked at and not spoken to: a control of a chat that names one, by its
/// session or its id, is refused in the Python Host's word and words, whatever it asks
/// (`server.py`, `_reject_janitor_control`). So is the removal of a janitor as an agent.
/// Anything else goes on as it came.
async fn looked_at_only(State(app): State<App>, request: Request, next: Next) -> Response {
    let refused = || {
        let told = json!({
            "error": "Janitors are inspection-only. Use their Pause or Configure controls.",
            "code": "janitor_inspection_only",
        });
        (StatusCode::FORBIDDEN, Json(told)).into_response()
    };
    let is_janitor = |named: &str| {
        let named = python::strip(named);
        !named.is_empty() && app.fleet.directory().janitor(named).is_some()
    };
    let path = request.uri().path().to_string();
    if request.method() == Method::DELETE
        && let Some(named) = path.strip_prefix("/agents/")
    {
        let named = percent_decoded(named);
        if is_janitor(named.trim_matches('/')) {
            return refused();
        }
        return next.run(request).await;
    }
    if request.method() != Method::POST || !CHAT_CONTROLS.contains(&path.as_str()) {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, request_body::JSON_LIMIT).await else {
        return too_large(true);
    };
    // Extract only `session` / `replace_sid` without allocating a full `Value` tree for large
    // message bodies (such as attachments or long prompts).
    struct OptStr(Option<String>);
    impl<'de> serde::Deserialize<'de> for OptStr {
        fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct V;
            impl<'de> serde::de::Visitor<'de> for V {
                type Value = Option<String>;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("any json value")
                }
                fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                    Ok(Some(v.to_owned()))
                }
                fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                    Ok(Some(v))
                }
                fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                    Ok(None)
                }
                fn visit_seq<A: serde::de::SeqAccess<'de>>(
                    self,
                    mut seq: A,
                ) -> Result<Self::Value, A::Error> {
                    while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
                    Ok(None)
                }
                fn visit_map<A: serde::de::MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> Result<Self::Value, A::Error> {
                    while map
                        .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                        .is_some()
                    {}
                    Ok(None)
                }
            }
            deserializer.deserialize_any(V).map(OptStr)
        }
    }
    #[derive(Default, Deserialize)]
    struct ControlPeek {
        #[serde(default)]
        session: Option<OptStr>,
        #[serde(default)]
        replace_sid: Option<OptStr>,
    }
    let peek: ControlPeek = serde_json::from_slice(&bytes).unwrap_or_default();
    let session = peek
        .session
        .and_then(|v| v.0)
        .filter(|text| !text.is_empty());
    let replace_sid = peek
        .replace_sid
        .and_then(|v| v.0)
        .filter(|text| !text.is_empty());
    if session
        .as_deref()
        .or(replace_sid.as_deref())
        .is_some_and(is_janitor)
    {
        return refused();
    }
    let request = Request::from_parts(parts, axum::body::Body::from(bytes));
    next.run(request).await
}

/// A part of a path as it was meant: `%41` is `A`. What is no such sign stays as it is.
fn percent_decoded(part: &str) -> String {
    let bytes = part.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok());
        let sign = hex.and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[at], sign) {
            (b'%', Some(sign)) => {
                out.push(sign);
                at += 3;
            }
            (other, _) => {
                out.push(other);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) async fn no_route() -> ApiError {
    ApiError::plain(StatusCode::NOT_FOUND, "not found")
}

// ---- who may ask: `edge/auth.rs` ----

// ---- who the Host is: `edge/server_info.rs` ----

// ---- who its agents are: `edge/agents.rs`; making one: `edge/make_agent.rs` ----

// ---- a conversation: `edge/conversation.rs` ----

// ---- the commands: `edge/commands.rs` ----

// ---- background jobs, and the agents' own tools ----------------------------------------------

fn has_owner_token(app: &App, principal: &Principal) -> bool {
    matches!(principal, Principal::Administrator) && !app.config.auth_token.is_empty()
}

/// An agent's own tool, calling its Host.
async fn run_tool(
    State(app): State<App>,
    Extension(principal): Extension<Principal>,
    seen: Option<Extension<crate::owner_token_log::Seen>>,
    Json(call): Json<ToolCall>,
) -> Json<ToolAnswer> {
    let owner_token = has_owner_token(&app, &principal);
    if let Some(Extension(seen)) = seen {
        let turn = call
            .env
            .get(crate::turn_identity::TURN_ENV)
            .is_some_and(|token| !token.trim().is_empty());
        if let Some(line) = crate::owner_token_log::tool_line(seen, &call, turn) {
            eprintln!("{line}");
        }
    }
    let caller_scope = match &principal {
        Principal::Administrator => "admin",
        Principal::Device { device_id, .. } => device_id.as_str(),
        Principal::Tools => "tools",
    };
    let turn_scope = call
        .env
        .get(crate::turn_identity::TURN_ENV)
        .map_or("", String::as_str);
    let scope = format!("{caller_scope}:{owner_token}:{}:{turn_scope}", call.tool);
    Json(
        app.tool_calls
            .run_idempotent(&scope, call.call_id.as_deref(), || {
                tools::run(&app, &call, owner_token)
            })
            .await,
    )
}

// ---- the stream of events: `edge/events.rs` ----

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests;
